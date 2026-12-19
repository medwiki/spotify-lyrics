//! Synchronous HTTPS used exclusively by the lookup worker.
use crate::{lookup::Error, providers::Provider};
use std::{
    collections::HashMap,
    ffi::c_void,
    ptr::{null, null_mut},
    time::{Duration, Instant},
};
use windows_sys::{core::w, Win32::Networking::WinHttp::*};

struct Handle(*mut c_void);
impl Handle {
    fn new(ptr: *mut c_void) -> Result<Self, Error> {
        if ptr.is_null() {
            Err(Error::Network)
        } else {
            Ok(Self(ptr))
        }
    }
}
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            WinHttpCloseHandle(self.0);
        }
    }
}

fn number(request: &Handle, field: u32) -> Option<u32> {
    let mut result = 0_u32;
    let mut len = 4;
    let ok = unsafe {
        WinHttpQueryHeaders(
            request.0,
            field | WINHTTP_QUERY_FLAG_NUMBER,
            null(),
            (&mut result as *mut u32).cast(),
            &mut len,
            null_mut(),
        )
    };
    (ok != 0).then_some(result)
}

#[derive(Default)]
pub struct Client {
    session: Option<Handle>,
    next: Option<Instant>,
    blocked: HashMap<Provider, Instant>,
}
impl Client {
    pub fn get(
        &mut self,
        provider: Provider,
        path: &str,
        canceled: impl Fn() -> bool,
    ) -> Result<Vec<u8>, Error> {
        if canceled() {
            return Err(Error::Network);
        }
        if !provider.allows(path) {
            return Err(Error::InvalidData);
        }
        if self
            .blocked
            .get(&provider)
            .is_some_and(|until| Instant::now() < *until)
        {
            return Err(Error::RateLimited);
        }
        if let Some(next) = self.next {
            std::thread::sleep(next.saturating_duration_since(Instant::now()));
        }
        self.next = Some(Instant::now() + Duration::from_millis(300));
        if canceled() {
            return Err(Error::Network);
        }
        if provider == Provider::Apple {
            self.blocked
                .insert(provider, Instant::now() + Duration::from_millis(3100));
        }
        let host: Vec<_> = provider
            .host()
            .ok_or(Error::InvalidData)?
            .encode_utf16()
            .chain([0])
            .collect();
        let path: Vec<_> = path.encode_utf16().chain(Some(0)).collect();
        // Reuse the worker's WinHTTP session across tracks. Creating it lazily
        // keeps a local-only installation free of network handles.
        unsafe {
            if self.session.is_none() {
                let agent = concat!(
                    "LyricPane v",
                    env!("CARGO_PKG_VERSION"),
                    " (",
                    env!("CARGO_PKG_REPOSITORY"),
                    ")"
                );
                let ident: Vec<_> = agent.encode_utf16().chain([0]).collect();
                let session = Handle::new(WinHttpOpen(
                    ident.as_ptr(),
                    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                    null(),
                    null(),
                    0,
                ))?;
                // Compression is optional. The size bound below is on decoded data.
                let compression =
                    WINHTTP_DECOMPRESSION_FLAG_GZIP | WINHTTP_DECOMPRESSION_FLAG_DEFLATE;
                WinHttpSetOption(
                    session.0,
                    WINHTTP_OPTION_DECOMPRESSION,
                    (&compression as *const u32).cast(),
                    4,
                );
                self.session = Some(session);
            }
            let session = self.session.as_ref().ok_or(Error::Network)?;
            let receive_ms = if provider == Provider::LyricsDb {
                10000
            } else {
                5500
            };
            let conn = Handle::new(WinHttpConnect(session.0, host.as_ptr(), 443, 0))?;
            let req = Handle::new(WinHttpOpenRequest(
                conn.0,
                w!("GET"),
                path.as_ptr(),
                null(),
                null(),
                null(),
                WINHTTP_FLAG_SECURE | WINHTTP_FLAG_ESCAPE_DISABLE_QUERY,
            ))?;
            let disabled = WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_REDIRECTS;
            if WinHttpSetTimeouts(req.0, 2500, 3500, 3500, receive_ms) == 0
                || WinHttpSetOption(
                    req.0,
                    WINHTTP_OPTION_DISABLE_FEATURE,
                    (&disabled as *const u32).cast(),
                    4,
                ) == 0
                || canceled()
                || WinHttpSendRequest(req.0, null(), 0, null(), 0, 0, 0) == 0
                || WinHttpReceiveResponse(req.0, null_mut()) == 0
            {
                return Err(Error::Network);
            }
            match number(&req, WINHTTP_QUERY_STATUS_CODE) {
                Some(200) => {}
                Some(401) if provider == Provider::Better => return Err(Error::NotFound),
                Some(404 | 204) => return Err(Error::NotFound),
                Some(429 | 503) => {
                    let wait = number(&req, WINHTTP_QUERY_RETRY_AFTER).unwrap_or(60).max(1);
                    self.blocked
                        .insert(provider, Instant::now() + Duration::from_secs(wait.into()));
                    return Err(Error::RateLimited);
                }
                _ => return Err(Error::Network),
            }
            if provider == Provider::LyricsDb {
                // Fuzzy results don't carry identifying metadata in the LRC body.
                let mut score = [0_u16; 32];
                let mut size = std::mem::size_of_val(&score) as u32;
                let ok = WinHttpQueryHeaders(
                    req.0,
                    WINHTTP_QUERY_CUSTOM,
                    w!("X-Match-Score"),
                    score.as_mut_ptr().cast(),
                    &mut size,
                    null_mut(),
                );
                if ok == 0
                    || !crate::providers::good_score(&String::from_utf16_lossy(
                        &score[..size as usize / 2],
                    ))
                {
                    return Err(Error::NotFound);
                }
            }
            const LIMIT: usize = 4 * 1024 * 1024;
            let capacity = number(&req, WINHTTP_QUERY_CONTENT_LENGTH).unwrap_or(4096) as usize;
            if capacity > LIMIT {
                return Err(Error::InvalidData);
            }
            let mut bytes = Vec::with_capacity(capacity.min(65536));
            let mut buf = [0u8; 16384];
            loop {
                if canceled() {
                    return Err(Error::Network);
                }
                let mut count = 0;
                if WinHttpReadData(req.0, buf.as_mut_ptr().cast(), buf.len() as u32, &mut count)
                    == 0
                {
                    return Err(Error::Network);
                }
                if count == 0 {
                    break;
                }
                if bytes.len() + count as usize > LIMIT {
                    return Err(Error::InvalidData);
                }
                bytes.extend_from_slice(&buf[..count as usize]);
            }
            Ok(bytes)
        }
    }
}
