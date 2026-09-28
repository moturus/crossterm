//! Motor OS event source.
//!
//! Motor OS has no `/dev/tty`: a program's terminal, when it has one, is its own
//! stdin, and `moto_rt::poll` is the only way to ask whether a byte is waiting
//! there. There is nothing else to wait on — the platform has no signals, so no
//! `SIGWINCH` self-pipe — which makes this source a single registry holding a
//! single file descriptor.

use std::{
    io::{self, IsTerminal},
    time::{Duration, Instant},
};

use moto_rt::poll;

use crate::event::sys::Waker;
use crate::event::{
    Event, KeyCode, KeyEvent, KeyModifiers,
    internal::InternalEvent,
    source::{
        EventSource,
        motor::{
            input::CrLfCoalescer,
            line_end::{self, Fill, LineEndInput, Peek},
            probe::{Reply, SizeProbe},
        },
    },
    sys::{motor::motor_error, parse::Parser},
    timeout::PollTimeout,
};

/// Registry token for stdin.
const STDIN_TOKEN: poll::Token = 0;
/// Registry token for the waker's registry.
const WAKE_TOKEN: poll::Token = 1;

/// The readiness that says the far end of stdin is gone. Neither can be asked
/// for — only `POLL_READABLE` may be registered — but both are delivered.
const HANGUP: poll::EventBits = poll::POLL_READ_CLOSED | poll::POLL_ERROR;

/// How long an incomplete escape sequence may remain idle before it is taken
/// to be as finished as it will ever be.
///
/// The serial console delivers input one byte per read, so `ESC [ A` arrives as
/// three of them. A decoder that never waited would report every arrow key as
/// `Esc` `[` `A`; one that never gave up would swallow the Escape key. `tmux`
/// spends its `escape-time` on exactly this, and Motor OS's own terminal
/// multiplexer settled on the same 50 ms.
const ESCAPE_TIME: Duration = Duration::from_millis(50);

/// A Motor OS stdio pipe carries at most half of a 4 KiB page, so one read of
/// this size takes everything the pipe holds. The parser therefore always sees a
/// burst whole, and no inner drain loop is needed.
const READ_BUFFER_SIZE: usize = 2048;

pub(crate) struct MotorInternalEventSource {
    registry: moto_rt::RtFd,
    input_fd: moto_rt::RtFd,
    parser: Parser,
    coalescer: CrLfCoalescer,
    probe: SizeProbe,
    buffer: [u8; READ_BUFFER_SIZE],
    /// When input last advanced an incomplete sequence. [`ESCAPE_TIME`] is an
    /// inter-byte inactivity timeout, not a deadline for the whole sequence.
    last_progress_at: Option<Instant>,
    waker: Waker,
    /// [`crate::event::set_line_end_reads`], as it was when this source was
    /// made, until it meets a runtime that cannot peek stdio.
    line_end_reads: bool,
}

/// The input descriptor, as line-end reads use it.
struct Input(moto_rt::RtFd);

impl LineEndInput for Input {
    fn peek(&mut self, buf: &mut [u8]) -> Peek {
        match moto_rt::net::peek(self.0, buf) {
            Ok(0) => Peek::Eof,
            Ok(count) => Peek::Bytes(count),
            Err(moto_rt::Error::NotReady) => Peek::NotReady,
            Err(moto_rt::Error::BadHandle) => Peek::Unsupported,
            Err(error) => Peek::Err(motor_error(error)),
        }
    }

    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        moto_rt::fs::read(self.0, buf).map_err(motor_error)
    }
}

impl MotorInternalEventSource {
    pub fn new() -> io::Result<Self> {
        let registry = poll::new().map_err(motor_error)?;

        Self::with_registry(registry).inspect_err(|_| {
            let _ = moto_rt::fs::close(registry);
        })
    }

    fn with_registry(registry: moto_rt::RtFd) -> io::Result<Self> {
        let input_fd = if moto_rt::fs::is_terminal(moto_rt::FD_TERMINAL) {
            moto_rt::FD_TERMINAL
        } else {
            moto_rt::FD_STDIN
        };
        // Only `POLL_READABLE` may be registered; hangup and error readiness are
        // reported without being asked for.
        poll::add(registry, input_fd, STDIN_TOKEN, poll::POLL_READABLE).map_err(motor_error)?;

        let waker = Waker::new()?;
        poll::add(
            registry,
            waker.registry_fd(),
            WAKE_TOKEN,
            poll::POLL_READABLE,
        )
        .map_err(motor_error)?;

        let is_terminal = io::stdout().is_terminal();
        crate::terminal::sys::motor::start_resize_mode(is_terminal)?;

        Ok(Self {
            registry,
            input_fd,
            parser: Parser::default(),
            coalescer: CrLfCoalescer::default(),
            // Asking a terminal how big it is means writing to it, which is only
            // worth doing when there is one there.
            probe: SizeProbe::new(is_terminal),
            buffer: [0u8; READ_BUFFER_SIZE],
            last_progress_at: None,
            waker,
            line_end_reads: crate::event::line_end_reads(),
        })
    }

    /// How much longer an incomplete sequence may remain idle, or `None` if
    /// the parser is not holding one.
    fn escape_time_left(&self) -> Option<Duration> {
        self.last_progress_at
            .map(|since| (since + ESCAPE_TIME).saturating_duration_since(Instant::now()))
    }

    /// Waits for readiness and returns what turned up, or `None` if the deadline
    /// passed first.
    ///
    /// `leftover` is `None` for "block indefinitely" and `Some(Duration::ZERO)`
    /// for "look, don't wait"; `moto_rt::poll::wait` honors both exactly.
    fn wait(&self, leftover: Option<Duration>) -> io::Result<Option<poll::Event>> {
        let deadline = leftover.map(|left| moto_rt::time::Instant::now() + left);
        let mut event = poll::Event::default();

        match poll::wait(self.registry, &mut event, 1, deadline).map_err(motor_error)? {
            0 => Ok(None),
            _ => Ok(Some(event)),
        }
    }

    /// Reads one burst of input, or with line-end reads the burst's first line,
    /// and hands it to the parser.
    fn fill_parser(&mut self) -> io::Result<()> {
        let kept = if self.line_end_reads {
            let mut input = Input(self.input_fd);
            match line_end::fill(
                &mut input,
                &mut self.buffer,
                &mut self.coalescer,
                &mut self.parser,
            )? {
                Fill::Took(kept) => kept,
                // Nothing is waiting after all: back to readiness and deadlines.
                Fill::NotReady => return Ok(()),
                Fill::Eof => return Err(hangup_error()),
                // An older rt.vdso: read as before, from now on.
                Fill::Unsupported => {
                    self.line_end_reads = false;
                    return self.fill_parser();
                }
            }
        } else {
            let read_count =
                moto_rt::fs::read(self.input_fd, &mut self.buffer).map_err(motor_error)?;
            if read_count == 0 {
                return Err(hangup_error());
            }

            let kept = self.coalescer.retain(&mut self.buffer[..read_count]);
            // Always "more to come": here a burst that ends mid-sequence says
            // nothing about whether the rest is on its way, so the escape timer
            // decides when a sequence has waited long enough instead.
            self.parser.advance(&self.buffer[..kept], true);
            kept
        };

        self.last_progress_at = if self.parser.is_mid_sequence() {
            // A read may contain just one byte on the serial console. As long
            // as input is making progress, give the rest of the sequence a
            // full inactivity interval in which to arrive.
            (kept != 0).then(Instant::now).or(self.last_progress_at)
        } else {
            None
        };

        Ok(())
    }
}

impl Drop for MotorInternalEventSource {
    fn drop(&mut self) {
        let _ = moto_rt::fs::close(self.registry);
    }
}

impl EventSource for MotorInternalEventSource {
    fn try_read(&mut self, timeout: Option<Duration>) -> io::Result<Option<InternalEvent>> {
        let timeout = PollTimeout::new(timeout);

        loop {
            if let Some(event) = self.parser.next() {
                match event {
                    InternalEvent::ResizeModeStatus(status) => {
                        self.probe.resize_mode_status(status);
                        continue;
                    }
                    InternalEvent::ResizeModeReport(columns, rows) => {
                        if self.probe.resize_mode_report(columns, rows) {
                            return Ok(Some(InternalEvent::Event(Event::Resize(columns, rows))));
                        }
                        continue;
                    }
                    InternalEvent::TextAreaSize(columns, rows) => {
                        if self.probe.text_area_reply(columns, rows) {
                            return Ok(Some(InternalEvent::Event(Event::Resize(columns, rows))));
                        }
                        continue;
                    }
                    InternalEvent::CursorPosition(column, row) => {
                        // A cursor position report may be the answer to the size
                        // probe this source sent rather than to anything the
                        // application asked for. There is one stdin, so somebody
                        // has to arbitrate.
                        match self.probe.reply(column, row) {
                            Reply::NotMine => {
                                return Ok(Some(InternalEvent::CursorPosition(column, row)));
                            }
                            Reply::SameSize => continue,
                            Reply::Resized(columns, rows) => {
                                return Ok(Some(InternalEvent::Event(Event::Resize(
                                    columns, rows,
                                ))));
                            }
                        }
                    }
                    event => return Ok(Some(event)),
                }
            }

            self.probe.probe();

            if self.escape_time_left().is_some_and(|left| left.is_zero()) {
                // Nothing followed within `ESCAPE_TIME`: that `ESC` was the
                // Escape key, or that sequence is never going to finish.
                self.parser.flush();
                self.last_progress_at = None;
                continue;
            }

            // A wait can end on any of three deadlines; only the caller's ends
            // the call. The probe's is what makes a terminal that changed shape
            // while nothing was being typed noticeable at all: without it a wait
            // for input blocks until there is some, and the next probe is only
            // ever sent on the way into the wait after that.
            let deadline = shorter(
                timeout.leftover(),
                shorter(
                    self.escape_time_left(),
                    self.probe.next_probe_in(Instant::now()),
                ),
            );
            let Some(ready) = self.wait(deadline)? else {
                if timeout.elapsed() {
                    return Ok(None);
                }
                continue;
            };

            if ready.token == WAKE_TOKEN {
                if super::take_ctrl_c_event() {
                    return Ok(Some(InternalEvent::Event(Event::Key(KeyEvent::new(
                        KeyCode::Char('c'),
                        KeyModifiers::CONTROL,
                    )))));
                }

                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "Poll operation was woken up by `Waker::wake`",
                ));
            }

            // A hangup does not mean there is nothing left to read: a peer that
            // writes and closes in one breath leaves its last bytes in the pipe,
            // and this readiness arrives with no `POLL_READABLE` beside it. So
            // read on any of these, and let a read of nothing be the end.
            if ready.events & (poll::POLL_READABLE | HANGUP) == 0 {
                continue;
            }

            self.fill_parser()?;
        }
    }

    fn waker(&self) -> Waker {
        self.waker.clone()
    }
}

/// The nearer of two optional deadlines, where `None` means "no deadline".
fn shorter(left: Option<Duration>, right: Option<Duration>) -> Option<Duration> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.min(right)),
        (left, None) => left,
        (None, right) => right,
    }
}

fn hangup_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "the terminal on the other end of stdin is gone",
    )
}
