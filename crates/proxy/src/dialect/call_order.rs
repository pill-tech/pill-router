//! Hands out the tool calls of a reply one after another.

use std::collections::VecDeque;

use crate::canonical::StreamEvent;

/// Finds the end of one JSON value as its text arrives in pieces.
///
/// Only the end matters, not whether the value is valid: once the outer
/// bracket or quote has closed, no further text can belong to it. A bare
/// number never ends here (another digit may follow), nor does empty text.
#[derive(Default)]
struct ValueEnd {
    depth: usize,
    in_string: bool,
    escaped: bool,
    /// Letters outside any bracket or string: `true`, `false`, `null`.
    word: String,
    ended: bool,
}

impl ValueEnd {
    /// The value has begun and more of it must come: a bracket or quote is
    /// open, or a word is unfinished. Not so for a bare number.
    fn is_open(&self) -> bool {
        !self.ended
            && (self.in_string
                || self.depth > 0
                || !self.word.is_empty()
                    && ["true", "false", "null"]
                        .iter()
                        .any(|w| w.starts_with(&self.word)))
    }

    fn push(&mut self, text: &str) {
        for c in text.chars() {
            if self.ended {
                return;
            }
            if self.in_string {
                match c {
                    _ if self.escaped => self.escaped = false,
                    '\\' => self.escaped = true,
                    '"' => {
                        self.in_string = false;
                        self.ended = self.depth == 0;
                    }
                    _ => {}
                }
                continue;
            }
            match c {
                '"' => self.in_string = true,
                '{' | '[' => self.depth += 1,
                '}' | ']' => {
                    self.depth = self.depth.saturating_sub(1);
                    self.ended = self.depth == 0;
                }
                _ if self.depth == 0 && c.is_ascii_alphabetic() && self.word.len() < 5 => {
                    self.word.push(c);
                    self.ended = matches!(self.word.as_str(), "true" | "false" | "null");
                }
                _ => {}
            }
        }
    }
}

/// One tool call of the reply.
struct Call {
    id: String,
    name: String,
    /// Arguments read while the call is held.
    arguments: String,
    /// Some arguments were read, held or not.
    begun: bool,
    /// Bytes its decoder keeps to find the call by, counted while it is held.
    key_bytes: usize,
    end: ValueEnd,
}

/// Something held back behind an unfinished tool call.
enum Held {
    /// A call, by its place in [`CallOrder::calls`].
    Call(usize),
    /// Anything else, and the bytes counted for it.
    Content(StreamEvent, usize),
}

/// Counted for each held entry on top of its payload, so that a great many
/// small or empty ones reach the cap too, and nothing held counts as 0.
const ENTRY_BYTES: usize = 64;

/// Bytes counted for a held content event.
fn content_len(ev: &StreamEvent) -> usize {
    let payload = match ev {
        StreamEvent::SignatureDelta { signature } => signature.len(),
        StreamEvent::ToolCallDelta { id, .. } => id.len() + output_len(ev),
        StreamEvent::ImageOutput { media_type, data } => media_type.len() + data.len(),
        StreamEvent::RawItem { item } => item.to_string().len(),
        _ => output_len(ev),
    };
    ENTRY_BYTES + payload
}

/// The part of them that is output text or arguments. An image is billed by
/// the piece; a signature or an opaque item is not the model's text.
fn output_len(ev: &StreamEvent) -> usize {
    match ev {
        StreamEvent::TextDelta { text }
        | StreamEvent::ThinkingDelta { text }
        | StreamEvent::RefusalDelta { text } => text.len(),
        StreamEvent::ToolCallDelta { arguments, .. } => arguments.len(),
        _ => 0,
    }
}

/// Puts the events of a reply in an order the writers can write.
///
/// An upstream may send the calls of one turn interleaved, and other output
/// between two pieces of a call's arguments. The writers know one open call
/// at a time, and anything else closes it. So a call that starts before the
/// one before it has ended is held, with everything after it, until that one
/// ends or the reply does; and content that comes inside a call's arguments
/// is held until the call ends. A call ends when its arguments are a whole
/// JSON value, or when its decoder says so ([`CallOrder::end`]).
#[derive(Default)]
pub(super) struct CallOrder {
    /// Every call, in the order they started.
    calls: Vec<Call>,
    /// The last call handed out, by its place in `calls`: the calls after it
    /// are held.
    live: Option<usize>,
    held: VecDeque<Held>,
    held_bytes: usize,
    /// The part of `held_bytes` that is output text or arguments.
    held_output_bytes: usize,
    /// The wire says when each call ends, so content waits for that even
    /// before the first argument or after a bare number. Without it, neither
    /// tells whether more is to come.
    ends_told: bool,
    /// Hold nothing: every event is handed out as it is read.
    unordered: bool,
    /// Output was read since the last [`CallOrder::sign_of_life`] that was
    /// not handed out at once.
    kept_back: bool,
}

impl CallOrder {
    /// For a wire that says when each call ends.
    pub(super) fn with_told_ends() -> Self {
        Self {
            ends_told: true,
            ..Self::default()
        }
    }

    pub(super) fn has_calls(&self) -> bool {
        !self.calls.is_empty()
    }

    pub(super) fn id(&self, pos: usize) -> &str {
        &self.calls[pos].id
    }

    pub(super) fn name(&self, pos: usize) -> &str {
        &self.calls[pos].name
    }

    /// Whether the call at `pos` has any arguments yet.
    pub(super) fn has_arguments(&self, pos: usize) -> bool {
        self.calls[pos].begun
    }

    pub(super) fn has_ended(&self, pos: usize) -> bool {
        self.calls[pos].end.ended
    }

    /// Bytes held back, everything included: 0 only when nothing is held.
    pub(super) fn held_bytes(&self) -> usize {
        self.held_bytes
    }

    /// The part of them that is output text or arguments.
    pub(super) fn held_output_bytes(&self) -> usize {
        self.held_output_bytes
    }

    /// A call starts: its place, for its arguments and its end.
    pub(super) fn start(&mut self, id: &str, name: &str, out: &mut Vec<StreamEvent>) -> usize {
        self.start_keyed(id, name, 0, out)
    }

    /// As [`CallOrder::start`], for a decoder that keeps `key_bytes` of its
    /// own to find the call by: they count toward the cap while it is held.
    pub(super) fn start_keyed(
        &mut self,
        id: &str,
        name: &str,
        key_bytes: usize,
        out: &mut Vec<StreamEvent>,
    ) -> usize {
        let pos = self.calls.len();
        self.held_bytes += ENTRY_BYTES + id.len() + name.len() + key_bytes;
        self.calls.push(Call {
            id: id.to_string(),
            name: name.to_string(),
            arguments: String::new(),
            begun: false,
            key_bytes,
            end: ValueEnd::default(),
        });
        self.held.push_back(Held::Call(pos));
        self.kept_back = true;
        self.release(self.unordered, out);
        pos
    }

    /// More arguments for the call at `pos`.
    pub(super) fn arguments(&mut self, pos: usize, arguments: &str, out: &mut Vec<StreamEvent>) {
        let call = &mut self.calls[pos];
        call.end.push(arguments);
        call.begun |= !arguments.is_empty();
        if self.unordered || self.live == Some(pos) {
            out.push(StreamEvent::ToolCallDelta {
                id: call.id.clone(),
                arguments: arguments.to_string(),
            });
        } else if self.live.is_none_or(|live| pos > live) {
            call.arguments.push_str(arguments);
            self.held_bytes += arguments.len();
            self.held_output_bytes += arguments.len();
            self.kept_back = true;
        }
        // Else a later call is open, and a writer would add this to that one:
        // trailing space of a whole value, or more of a call that the end of
        // the reply cut off. It is dropped.
        self.release(false, out);
    }

    /// The call at `pos` gets no more arguments.
    pub(super) fn end(&mut self, pos: usize, out: &mut Vec<StreamEvent>) {
        self.calls[pos].end.ended = true;
        self.release(false, out);
    }

    /// Output that is not a call's: held too while a call is, to stay behind
    /// it, and while it would cut the arguments of the call handed out last.
    /// Never [`StreamEvent::Progress`]: writers write nothing for it.
    pub(super) fn content(&mut self, ev: StreamEvent, out: &mut Vec<StreamEvent>) {
        let inside = self.live.is_some_and(|live| {
            let end = &self.calls[live].end;
            if self.ends_told {
                !end.ended
            } else {
                end.is_open()
            }
        });
        let hold = !self.unordered && (inside || !self.held.is_empty());
        if !hold || matches!(ev, StreamEvent::Progress) {
            out.push(ev);
            return;
        }
        let bytes = content_len(&ev);
        self.held_bytes += bytes;
        self.held_output_bytes += output_len(&ev);
        self.held.push_back(Held::Content(ev, bytes));
        self.kept_back = true;
    }

    /// The reply ends: hand out everything held, whole or not.
    pub(super) fn release_all(&mut self, out: &mut Vec<StreamEvent>) {
        self.release(true, out);
    }

    /// Hold nothing from now on: what was held so far.
    pub(super) fn stop_holding(&mut self) -> Vec<StreamEvent> {
        self.unordered = true;
        let mut out = Vec::new();
        self.release(true, &mut out);
        out
    }

    /// At the end of a frame: held output is still the upstream at work. Not
    /// `Progress`: that counts as output, and these bytes count once they
    /// are handed out.
    pub(super) fn sign_of_life(&mut self, out: &mut Vec<StreamEvent>) {
        if std::mem::take(&mut self.kept_back) && !out.iter().any(StreamEvent::is_progress) {
            out.push(StreamEvent::Keepalive);
        }
    }

    /// Hand out what is held, in order, up to the next call that has to wait
    /// for the one before it (or everything, with `all`).
    fn release(&mut self, all: bool, out: &mut Vec<StreamEvent>) {
        while all || self.live.is_none_or(|live| self.calls[live].end.ended) {
            match self.held.pop_front() {
                Some(Held::Call(pos)) => {
                    let call = &mut self.calls[pos];
                    let arguments = std::mem::take(&mut call.arguments);
                    self.held_bytes -= ENTRY_BYTES
                        + call.id.len()
                        + call.name.len()
                        + call.key_bytes
                        + arguments.len();
                    self.held_output_bytes -= arguments.len();
                    out.push(StreamEvent::ToolCallStart {
                        id: call.id.clone(),
                        name: call.name.clone(),
                    });
                    if !arguments.is_empty() {
                        out.push(StreamEvent::ToolCallDelta {
                            id: call.id.clone(),
                            arguments,
                        });
                    }
                    self.live = Some(pos);
                }
                Some(Held::Content(ev, bytes)) => {
                    self.held_bytes -= bytes;
                    self.held_output_bytes -= output_len(&ev);
                    out.push(ev);
                }
                None => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether `pieces`, in order, end a value, and at which piece.
    fn ends_at(pieces: &[&str]) -> Option<usize> {
        let mut end = ValueEnd::default();
        pieces.iter().position(|p| {
            end.push(p);
            end.ended
        })
    }

    #[test]
    fn a_value_ends_with_its_outer_bracket_quote_or_word() {
        assert_eq!(ends_at(&["{", "\"a\": [1, {}]", "}"]), Some(2));
        assert_eq!(ends_at(&[" [", "]"]), Some(1));
        // Brackets and escaped quotes inside a string end nothing, wherever
        // the pieces split.
        assert_eq!(ends_at(&["{\"a\":\"}\\", "\"}", "\"", "}"]), Some(3));
        assert_eq!(ends_at(&["\"a\\\\", "\""]), Some(1));
        assert_eq!(ends_at(&["nu", "ll"]), Some(1));
        assert_eq!(ends_at(&["true"]), Some(0));
        // Nothing yet, or a number that may go on.
        assert_eq!(ends_at(&["", " \n"]), None);
        assert_eq!(ends_at(&["1", "2"]), None);
        assert_eq!(ends_at(&["{\"a\": {}"]), None);
    }

    /// Everything held counts toward the cap, but only text and arguments
    /// count as output.
    #[test]
    fn images_signatures_and_opaque_items_are_held_but_are_no_output_text() {
        let mut order = CallOrder::default();
        let mut out = Vec::new();
        let call = order.start("a", "f", &mut out);
        order.arguments(call, "{", &mut out);
        let item = serde_json::json!({"type": "web_search_call"});
        let raw = item.to_string().len();
        for (ev, payload, output) in [
            (StreamEvent::TextDelta { text: "abc".into() }, 3, 3),
            // Empty, but an entry all the same.
            (
                StreamEvent::TextDelta {
                    text: String::new(),
                },
                0,
                0,
            ),
            (
                StreamEvent::ToolCallDelta {
                    id: "item".into(),
                    arguments: "{}".into(),
                },
                6,
                2,
            ),
            (
                StreamEvent::ImageOutput {
                    media_type: "image/png".into(),
                    data: "AAAA".into(),
                },
                13,
                0,
            ),
            (
                StreamEvent::SignatureDelta {
                    signature: "sig".into(),
                },
                3,
                0,
            ),
            (StreamEvent::RawItem { item }, raw, 0),
        ] {
            let before = (order.held_bytes(), order.held_output_bytes());
            order.content(ev, &mut out);
            assert_eq!(order.held_bytes() - before.0, ENTRY_BYTES + payload);
            assert_eq!(order.held_output_bytes() - before.1, output);
        }
        out.clear();
        order.arguments(call, "}", &mut out);
        assert_eq!(out.len(), 7);
        assert_eq!((order.held_bytes(), order.held_output_bytes()), (0, 0));
    }
}
