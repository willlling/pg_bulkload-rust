//! Pin the first server frame on verified TLS when SCRAM-PLUS is not required.
//! With channel binding disabled the driver would otherwise also accept trust,
//! MD5 or a request for the raw credential. The driver handles the remaining
//! exchange, including server signature verification for pool SCRAM.
use postgres::tls::{ChannelBinding, MakeTlsConnect, TlsConnect, TlsStream};
use std::{
    io,
    pin::Pin,
    task::{Context, Poll, ready},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

const SCRAM: &[u8] = b"R\0\0\0\x17\0\0\0\x0aSCRAM-SHA-256\0\0";

const TOKEN: &[u8] = b"R\0\0\0\x08\0\0\0\x03";

pub(super) struct Guard<T>(T, &'static [u8]);

impl<T> Guard<T> {
    pub fn pool(inner: T) -> Self {
        Self(inner, SCRAM)
    }
    pub fn iam(inner: T) -> Self {
        Self(inner, TOKEN)
    }
}

impl<S, T: MakeTlsConnect<S>> MakeTlsConnect<S> for Guard<T>
where
    <T::TlsConnect as TlsConnect<S>>::Future: Send + 'static,
{
    type Stream = Checked<T::Stream>;
    type TlsConnect = Guard<T::TlsConnect>;
    type Error = T::Error;

    fn make_tls_connect(&mut self, domain: &str) -> Result<Self::TlsConnect, Self::Error> {
        self.0
            .make_tls_connect(domain)
            .map(|tls| Guard(tls, self.1))
    }
}

impl<S, T: TlsConnect<S>> TlsConnect<S> for Guard<T>
where
    T::Future: Send + 'static,
{
    type Stream = Checked<T::Stream>;
    type Error = T::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Stream, Self::Error>> + Send>>;

    fn connect(self, stream: S) -> Self::Future {
        let handshake = self.0.connect(stream);
        Box::pin(async move {
            Ok(Checked {
                inner: handshake.await?,
                remaining: self.1,
            })
        })
    }
}

pub(super) struct Checked<T> {
    inner: T,
    remaining: &'static [u8],
}

impl<T: TlsStream + Unpin> TlsStream for Checked<T> {
    fn channel_binding(&self) -> ChannelBinding {
        self.inner.channel_binding()
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for Checked<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.remaining.is_empty() || buf.remaining() == 0 {
            return Pin::new(&mut self.inner).poll_read(cx, buf);
        }
        // A matching partial frame cannot trigger a response. Never forward
        // the mismatching byte, even across fragmented TLS records.
        let len = buf.remaining().min(self.remaining.len());
        let mut bytes = [0; SCRAM.len()];
        let mut part = ReadBuf::new(&mut bytes[..len]);
        ready!(Pin::new(&mut self.inner).poll_read(cx, &mut part))?;
        let Some(rest) = self.remaining.strip_prefix(part.filled()) else {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected authentication challenge",
            )));
        };
        self.remaining = rest;
        buf.put_slice(part.filled());
        Poll::Ready(Ok(()))
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Checked<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::Waker;

    fn read(offer: &'static [u8], bytes: &[u8], chunk: usize) -> io::Result<Vec<u8>> {
        let mut stream = Checked {
            inner: bytes,
            remaining: offer,
        };
        let mut output = vec![];
        let mut cx = Context::from_waker(Waker::noop());
        while !stream.inner.is_empty() {
            let mut data = vec![0; chunk];
            let mut buf = ReadBuf::new(&mut data);
            let Poll::Ready(result) = Pin::new(&mut stream).poll_read(&mut cx, &mut buf) else {
                panic!("slice read unexpectedly pending")
            };
            result?;
            assert!(!buf.filled().is_empty());
            output.extend_from_slice(buf.filled());
        }
        Ok(output)
    }

    #[test]
    fn only_exact_offer_then_passthrough() {
        for offer in [SCRAM, TOKEN] {
            let bytes = [offer, b"subsequent messages"].concat();
            for chunk in 1..=bytes.len() {
                assert_eq!(read(offer, &bytes, chunk).unwrap(), bytes);
                for i in 0..offer.len() {
                    let mut bad = bytes.clone();
                    bad[i] ^= 1;
                    assert_eq!(
                        read(offer, &bad, chunk).unwrap_err().kind(),
                        io::ErrorKind::InvalidData
                    );
                }
            }
        }
    }
}
