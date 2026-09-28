//! Line-end reads: take input no further than the end of the line.
//!
//! A shell's line editor must leave what follows an Enter for the command the
//! line runs. Motor OS can show waiting input without consuming it, so one fill
//! peeks, then reads exactly through the first CR or LF. One Enter arrives as CR
//! LF from a console or an `rmux` pane and as a lone CR over `ssh`, so after a
//! CR it peeks one byte more and takes it only if it is the LF of the pair. An
//! LF that is not there yet is left to whoever reads next.
//!
//! The I/O is behind [`LineEndInput`], so the logic is unit-tested on the host
//! with scripted results.

use std::io;

use super::input::CrLfCoalescer;
use crate::event::sys::parse::Parser;

/// What a peek at the waiting input found.
pub(crate) enum Peek {
    /// This many bytes, copied and still unread; never zero.
    Bytes(usize),
    /// The input is open and empty.
    NotReady,
    Eof,
    /// The runtime cannot peek this input.
    Unsupported,
    Err(io::Error),
}

pub(crate) trait LineEndInput {
    /// Copies waiting input into `buf` without consuming it, and never waits.
    fn peek(&mut self, buf: &mut [u8]) -> Peek;
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize>;
}

/// What one [`fill`] did.
#[derive(Debug, PartialEq)]
pub(crate) enum Fill {
    /// Input was taken; this many bytes of it reached the parser.
    Took(usize),
    NotReady,
    Eof,
    Unsupported,
}

/// How much of `peeked` one fill takes: through the first CR or LF, or all of
/// it if there is neither. An LF after that CR is left to the post-CR peek.
pub(crate) fn line_end_take(peeked: &[u8]) -> usize {
    peeked
        .iter()
        .position(|&byte| byte == b'\r' || byte == b'\n')
        .map_or(peeked.len(), |end| end + 1)
}

/// Takes waiting input through its first line ending, and an LF waiting right
/// after a CR, and hands it through `coalescer` to `parser`. `buffer` bounds
/// one fill.
pub(crate) fn fill(
    input: &mut impl LineEndInput,
    buffer: &mut [u8],
    coalescer: &mut CrLfCoalescer,
    parser: &mut Parser,
) -> io::Result<Fill> {
    let peeked = match input.peek(buffer) {
        Peek::Bytes(peeked) => peeked,
        Peek::NotReady => return Ok(Fill::NotReady),
        Peek::Eof => return Ok(Fill::Eof),
        Peek::Unsupported => return Ok(Fill::Unsupported),
        Peek::Err(err) => return Err(err),
    };

    // A read may return less than was peeked, e.g. at the boundary of what a
    // relay handed back and what the pipe holds.
    let take = line_end_take(&buffer[..peeked]);
    let mut taken = 0;
    while taken < take {
        match input.read(&mut buffer[taken..take]) {
            Ok(0) if taken == 0 => return Ok(Fill::Eof),
            Ok(0) => break,
            Ok(read) => taken += read,
            // Deliver what was taken; a lasting error shows on the next fill.
            Err(_) if taken > 0 => break,
            Err(err) => return Err(err),
        }
    }

    // Look once, now, and never wait: a lone CR is a whole Enter, and an LF
    // that is not here yet is for whoever reads next.
    let mut lf = [0u8; 1];
    let lf_len = usize::from(
        buffer[..taken].last() == Some(&b'\r')
            && matches!(input.peek(&mut lf), Peek::Bytes(_))
            && lf[0] == b'\n'
            && matches!(input.read(&mut lf), Ok(1)),
    );

    let kept = coalescer.retain(&mut buffer[..taken]);
    parser.advance(&buffer[..kept], true);
    let kept_lf = coalescer.retain(&mut lf[..lf_len]);
    parser.advance(&lf[..kept_lf], true);
    Ok(Fill::Took(kept + kept_lf))
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io;

    use super::{Fill, LineEndInput, Peek, fill, line_end_take};
    use crate::event::source::motor::input::CrLfCoalescer;
    use crate::event::sys::parse::Parser;
    use crate::event::{Event, KeyCode, internal::InternalEvent};

    /// Input with scripted peek and read results.
    #[derive(Default)]
    struct Script {
        /// What a peek or a read finds now.
        waiting: VecDeque<u8>,
        /// Arrives once the first read has returned.
        after_first_read: Vec<u8>,
        /// The most one read returns.
        read_limit: Option<usize>,
        closed: bool,
        unsupported: bool,
        failing: bool,
        peeks: usize,
        reads: usize,
    }

    impl Script {
        fn new(waiting: &[u8]) -> Self {
            Script {
                waiting: waiting.iter().copied().collect(),
                ..Default::default()
            }
        }

        fn unread(&self) -> Vec<u8> {
            self.waiting.iter().copied().collect()
        }
    }

    impl LineEndInput for Script {
        fn peek(&mut self, buf: &mut [u8]) -> Peek {
            self.peeks += 1;
            if self.unsupported {
                return Peek::Unsupported;
            }
            if self.failing {
                return Peek::Err(io::Error::other("peek failed"));
            }
            if self.waiting.is_empty() {
                return if self.closed {
                    Peek::Eof
                } else {
                    Peek::NotReady
                };
            }
            let count = buf.len().min(self.waiting.len());
            for (dst, src) in buf.iter_mut().zip(&self.waiting) {
                *dst = *src;
            }
            Peek::Bytes(count)
        }

        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let limit = self.read_limit.unwrap_or(usize::MAX);
            let count = buf.len().min(self.waiting.len()).min(limit);
            for dst in &mut buf[..count] {
                *dst = self.waiting.pop_front().unwrap();
            }
            self.reads += 1;
            if self.reads == 1 {
                self.waiting.extend(self.after_first_read.drain(..));
            }
            Ok(count)
        }
    }

    /// A line-end fill with a `buffer_len`-byte buffer, and the events it
    /// completed.
    struct Reader {
        coalescer: CrLfCoalescer,
        parser: Parser,
        buffer: Vec<u8>,
    }

    impl Reader {
        fn new(buffer_len: usize) -> Self {
            Reader {
                coalescer: CrLfCoalescer::default(),
                parser: Parser::default(),
                buffer: vec![0; buffer_len],
            }
        }

        fn fill(&mut self, script: &mut Script) -> (Fill, Vec<InternalEvent>) {
            let filled = fill(
                script,
                &mut self.buffer,
                &mut self.coalescer,
                &mut self.parser,
            )
            .unwrap();
            (filled, self.parser.by_ref().collect())
        }
    }

    fn keys(codes: &[KeyCode]) -> Vec<InternalEvent> {
        codes
            .iter()
            .map(|code| InternalEvent::Event(Event::Key((*code).into())))
            .collect()
    }

    #[test]
    fn test_take_ends_at_the_first_line_ending() {
        assert_eq!(line_end_take(b"ab\r\nq"), 3);
        assert_eq!(line_end_take(b"ab\r"), 3);
        assert_eq!(line_end_take(b"ab\rx"), 3);
        assert_eq!(line_end_take(b"ab\nq"), 3);
        assert_eq!(line_end_take(b"\r\r\n"), 1);
        assert_eq!(line_end_take(b"abc"), 3);
    }

    #[test]
    fn test_crlf_together_is_one_enter_and_the_rest_stays() {
        let mut script = Script::new(b"ls\r\nq");
        let (filled, events) = Reader::new(64).fill(&mut script);
        assert_eq!(filled, Fill::Took(3));
        assert_eq!(
            events,
            keys(&[KeyCode::Char('l'), KeyCode::Char('s'), KeyCode::Enter])
        );
        assert_eq!(script.unread(), b"q");
    }

    #[test]
    fn test_an_lf_past_a_full_peek_is_taken() {
        let mut script = Script::new(b"abc\r\nq");
        let (_, events) = Reader::new(4).fill(&mut script);
        assert_eq!(events.last(), keys(&[KeyCode::Enter]).last());
        assert_eq!(script.unread(), b"q");
    }

    #[test]
    fn test_an_lf_that_arrives_after_the_read_is_taken() {
        let mut script = Script::new(b"ab\r");
        script.after_first_read = b"\nq".to_vec();
        let (_, events) = Reader::new(64).fill(&mut script);
        assert_eq!(events.len(), 3);
        assert_eq!(script.unread(), b"q");
    }

    #[test]
    fn test_a_byte_after_cr_other_than_lf_stays() {
        let mut script = Script::new(b"ab\rx");
        let (filled, _) = Reader::new(64).fill(&mut script);
        assert_eq!(filled, Fill::Took(3));
        assert_eq!(script.unread(), b"x");
    }

    #[test]
    fn test_cr_lf_lf_takes_one_lf() {
        let mut script = Script::new(b"\r\n\nq");
        let (_, events) = Reader::new(64).fill(&mut script);
        assert_eq!(events, keys(&[KeyCode::Enter]));
        assert_eq!(script.unread(), b"\nq");
    }

    #[test]
    fn test_a_lone_lf_is_its_own_line_end() {
        // Enter or Ctrl+J, as raw mode has it: the key is the parser's business.
        let mut script = Script::new(b"a\nq");
        let (filled, events) = Reader::new(64).fill(&mut script);
        assert_eq!(filled, Fill::Took(2));
        assert_eq!(events.len(), 2);
        assert_eq!(script.unread(), b"q");
    }

    #[test]
    fn test_no_lf_yet_returns_enter_without_waiting() {
        let mut script = Script::new(b"ab\r");
        let mut reader = Reader::new(64);
        let (_, events) = reader.fill(&mut script);
        assert_eq!(events.len(), 3);
        assert_eq!(script.peeks, 2);

        // A late LF is left for the next reader: here, this one.
        script.waiting.extend(b"\nq");
        let (_, events) = reader.fill(&mut script);
        assert_eq!(events, vec![]);
        assert_eq!(script.unread(), b"q");
    }

    #[test]
    fn test_eof_after_cr_comes_after_the_enter() {
        let mut script = Script::new(b"ab\r");
        script.closed = true;
        let mut reader = Reader::new(64);
        let (filled, events) = reader.fill(&mut script);
        assert_eq!(filled, Fill::Took(3));
        assert_eq!(events.len(), 3);
        assert_eq!(reader.fill(&mut script).0, Fill::Eof);
    }

    #[test]
    fn test_nothing_waiting_is_not_ready_or_eof() {
        let mut script = Script::new(b"");
        assert_eq!(Reader::new(64).fill(&mut script).0, Fill::NotReady);
        script.closed = true;
        assert_eq!(Reader::new(64).fill(&mut script).0, Fill::Eof);
    }

    #[test]
    fn test_short_reads_take_exactly_the_line() {
        let mut script = Script::new(b"ab\r\nq");
        script.read_limit = Some(1);
        let (_, events) = Reader::new(64).fill(&mut script);
        assert_eq!(events.len(), 3);
        assert_eq!(script.reads, 4);
        assert_eq!(script.unread(), b"q");
    }

    #[test]
    fn test_an_unsupported_peek_takes_nothing() {
        let mut script = Script::new(b"ab\r");
        script.unsupported = true;
        assert_eq!(Reader::new(64).fill(&mut script).0, Fill::Unsupported);
        assert_eq!(script.unread(), b"ab\r");
    }

    #[test]
    fn test_a_peek_error_is_an_error() {
        let mut script = Script::new(b"ab\r");
        script.failing = true;
        let mut reader = Reader::new(64);
        let error = fill(
            &mut script,
            &mut reader.buffer,
            &mut reader.coalescer,
            &mut reader.parser,
        );
        assert!(error.is_err());
        assert_eq!(script.unread(), b"ab\r");
    }

    #[test]
    fn test_a_partial_escape_sequence_waits_for_its_end() {
        let mut script = Script::new(b"\x1b[");
        let mut reader = Reader::new(64);
        assert_eq!(reader.fill(&mut script), (Fill::Took(2), vec![]));
        assert!(reader.parser.is_mid_sequence());

        script.waiting.extend(b"A");
        assert_eq!(reader.fill(&mut script).1, keys(&[KeyCode::Up]));
    }
}
