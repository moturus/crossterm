#[cfg(feature = "use-dev-tty")]
pub(crate) mod tty;

#[cfg(not(feature = "use-dev-tty"))]
pub(crate) mod mio;

#[cfg(feature = "use-dev-tty")]
pub(crate) use self::tty::UnixInternalEventSource;

#[cfg(not(feature = "use-dev-tty"))]
pub(crate) use self::mio::UnixInternalEventSource;

use crate::terminal::sys::file_descriptor::FileDesc;

/// How many bytes `fd` holds that a `read` would return without waiting.
fn bytes_available(fd: &FileDesc) -> std::io::Result<u64> {
    // SAFETY: `fd` owns or borrows the descriptor for at least this call.
    let fd = unsafe { rustix::fd::BorrowedFd::borrow_raw(fd.raw_fd()) };
    Ok(rustix::io::ioctl_fionread(fd)?)
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        os::unix::net::UnixStream,
        time::Duration,
    };

    use super::UnixInternalEventSource;
    use crate::event::{
        Event, KeyCode, KeyEvent, KeyModifiers, internal::InternalEvent, source::EventSource,
    };
    use crate::terminal::sys::file_descriptor::FileDesc;

    /// Long enough never to expire when an event is due; a lost event fails the
    /// test after it instead of hanging it.
    const WAIT: Option<Duration> = Some(Duration::from_secs(5));

    /// A line-end source over a socket pair, whose input side answers FIONREAD
    /// and polls as a tty does. Returns the writer, and a second handle on the
    /// input for what the source leaves unread.
    fn line_end_source() -> (UnixInternalEventSource, UnixStream, UnixStream) {
        let (input, writer) = UnixStream::pair().unwrap();
        let unread = input.try_clone().unwrap();
        unread.set_nonblocking(true).unwrap();
        #[cfg(feature = "libc")]
        let input = FileDesc::new(std::os::unix::io::IntoRawFd::into_raw_fd(input), true);
        #[cfg(not(feature = "libc"))]
        let input = FileDesc::Owned(input.into());
        let source = UnixInternalEventSource::from_file_descriptor(input, true).unwrap();
        (source, writer, unread)
    }

    fn next_key(source: &mut UnixInternalEventSource) -> KeyEvent {
        match source.try_read(WAIT).unwrap() {
            Some(InternalEvent::Event(Event::Key(key))) => key,
            other => panic!("expected a key, got {other:?}"),
        }
    }

    fn unread_bytes(unread: &mut UnixStream) -> Vec<u8> {
        let mut bytes = vec![0; 64];
        let count = unread.read(&mut bytes).unwrap_or(0);
        bytes.truncate(count);
        bytes
    }

    #[test]
    fn test_line_end_reads_leave_input_after_enter() {
        let (mut source, mut writer, mut unread) = line_end_source();
        writer.write_all(b"a\rrest").unwrap();

        assert_eq!(next_key(&mut source), KeyCode::Char('a').into());
        assert_eq!(next_key(&mut source), KeyCode::Enter.into());
        assert_eq!(unread_bytes(&mut unread), b"rest");
    }

    #[test]
    fn test_line_end_reads_need_no_new_readiness_for_queued_keys() {
        let (mut source, mut writer, mut unread) = line_end_source();
        writer.write_all(b"ab").unwrap();

        assert_eq!(next_key(&mut source), KeyCode::Char('a').into());
        assert_eq!(next_key(&mut source), KeyCode::Char('b').into());
        assert_eq!(source.try_read(Some(Duration::ZERO)).unwrap(), None);
        assert_eq!(unread_bytes(&mut unread), b"");
    }

    #[test]
    fn test_line_end_reads_keep_a_lone_escape() {
        let (mut source, mut writer, _unread) = line_end_source();
        writer.write_all(b"\x1b").unwrap();
        assert_eq!(next_key(&mut source), KeyCode::Esc.into());

        writer.write_all(b"b").unwrap();
        assert_eq!(next_key(&mut source), KeyCode::Char('b').into());
    }

    #[test]
    fn test_line_end_reads_parse_sequences_queued_together() {
        let (mut source, mut writer, mut unread) = line_end_source();
        writer.write_all("\x1bb\x1b[A\u{e9}\rx".as_bytes()).unwrap();

        assert_eq!(
            next_key(&mut source),
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT)
        );
        assert_eq!(next_key(&mut source), KeyCode::Up.into());
        assert_eq!(next_key(&mut source), KeyCode::Char('\u{e9}').into());
        assert_eq!(next_key(&mut source), KeyCode::Enter.into());
        assert_eq!(unread_bytes(&mut unread), b"x");
    }
}
