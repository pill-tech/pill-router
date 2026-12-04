//! Headerless response classification (JSON vs SSE) without byte loss.
//!
//! Some upstreams (notably server-side compaction endpoints) answer with no or
//! misleading `content-type`. We read just enough of the body to find the first
//! non-whitespace byte, classify, and hand back a stream that replays every
//! consumed chunk exactly, followed by the untouched remainder.

use bytes::Bytes;
use futures::stream::{self, BoxStream, Stream, StreamExt};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BodyKind {
    Sse,
    Json,
    /// Empty body or unrecognized leading byte.
    Unknown,
}

impl BodyKind {
    pub fn content_type(&self) -> &'static str {
        match self {
            BodyKind::Sse => "text/event-stream",
            BodyKind::Json => "application/json",
            BodyKind::Unknown => "application/octet-stream",
        }
    }
}

/// Classify by the first non-whitespace byte.
pub fn classify_prefix(prefix: &[u8]) -> Option<BodyKind> {
    let first = prefix.iter().find(|b| !b.is_ascii_whitespace())?;
    Some(match first {
        b'{' | b'[' => BodyKind::Json,
        // `data:`, `event:`, `id:`, `retry:` fields or a `:` comment line.
        b'd' | b'e' | b'i' | b'r' | b':' => BodyKind::Sse,
        _ => BodyKind::Unknown,
    })
}

/// Max bytes read while looking for the first non-whitespace byte. A body that is
/// still only whitespace past this is classified as [`BodyKind::Unknown`].
pub const MAX_SNIFF_BYTES: usize = 256 * 1024;

/// Sniff a body stream. Returns the kind and a stream yielding the exact same bytes.
pub async fn sniff_body<S, E>(
    mut body: S,
) -> Result<(BodyKind, BoxStream<'static, Result<Bytes, E>>), E>
where
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: Send + 'static,
{
    let mut consumed: Vec<Bytes> = Vec::new();
    let mut consumed_len = 0usize;
    let mut kind = BodyKind::Unknown;
    loop {
        if consumed_len > MAX_SNIFF_BYTES {
            break;
        }
        match body.next().await {
            Some(Ok(chunk)) => {
                let found = classify_prefix(&chunk);
                consumed_len += chunk.len();
                consumed.push(chunk);
                if let Some(k) = found {
                    kind = k;
                    break;
                }
            }
            Some(Err(e)) => return Err(e),
            None => break,
        }
    }
    let replay = stream::iter(consumed.into_iter().map(Ok));
    Ok((kind, replay.chain(body).boxed()))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn run(chunks: Vec<&'static [u8]>) -> (BodyKind, Vec<u8>) {
        let s = stream::iter(
            chunks
                .into_iter()
                .map(|c| Ok::<_, ()>(Bytes::from_static(c))),
        );
        let (k, out) = sniff_body(s).await.unwrap();
        let bytes: Vec<u8> = out.map(|r| r.unwrap()).collect::<Vec<_>>().await.concat();
        (k, bytes)
    }

    #[tokio::test]
    async fn classifies_without_loss() {
        let (k, b) = run(vec![b"  \n", b"\t", b"{\"a\":1}"]).await;
        assert_eq!(k, BodyKind::Json);
        assert_eq!(b, b"  \n\t{\"a\":1}");
        let (k, b) = run(vec![b"\n", b"data: x\n\n", b"data: y\n\n"]).await;
        assert_eq!(k, BodyKind::Sse);
        assert_eq!(b, b"\ndata: x\n\ndata: y\n\n");
        let (k, b) = run(vec![]).await;
        assert_eq!(k, BodyKind::Unknown);
        assert!(b.is_empty());
    }

    #[tokio::test]
    async fn whitespace_flood_is_bounded() {
        // An endless whitespace stream must not be buffered forever.
        let s = stream::repeat_with(|| Ok::<_, ()>(Bytes::from(vec![b' '; 64 * 1024])));
        let (k, _) = sniff_body(s.boxed()).await.unwrap();
        assert_eq!(k, BodyKind::Unknown);
    }
}
