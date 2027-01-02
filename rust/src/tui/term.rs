use std::io::{self, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    Backspace,
    Esc,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PgUp,
    PgDown,
    Delete,
    CtrlC,
    CtrlB,
    CtrlF,
    CtrlD,
}

pub fn is_terminal_stdout() -> bool {
    unsafe { libc::isatty(libc::STDOUT_FILENO) == 1 }
}

pub fn terminal_size() -> (usize, usize) {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let fd = libc::STDOUT_FILENO;
    if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) } == 0 && ws.ws_col > 0 && ws.ws_row > 0
    {
        return (ws.ws_col as usize, ws.ws_row as usize);
    }
    (80, 24)
}

pub struct RawTerminal {
    tty_fd: RawFd,
    owns_fd: bool,
    orig: libc::termios,
}

impl RawTerminal {
    pub fn enter() -> io::Result<Self> {
        // Prefer /dev/tty if stdin is not a tty (e.g. --import - piped on stdin).
        let (tty_fd, owns_fd) = if unsafe { libc::isatty(libc::STDIN_FILENO) == 1 } {
            (libc::STDIN_FILENO, false)
        } else {
            let path = std::ffi::CString::new("/dev/tty").unwrap();
            let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDONLY) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            (fd, true)
        };

        let mut orig: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(tty_fd, &mut orig) } != 0 {
            let err = io::Error::last_os_error();
            if owns_fd {
                unsafe { libc::close(tty_fd) };
            }
            return Err(err);
        }

        let mut raw = orig;
        raw.c_iflag &= !(libc::IGNBRK
            | libc::BRKINT
            | libc::PARMRK
            | libc::ISTRIP
            | libc::INLCR
            | libc::IGNCR
            | libc::ICRNL
            | libc::IXON);
        raw.c_lflag &= !(libc::ECHO | libc::ECHONL | libc::ICANON | libc::ISIG | libc::IEXTEN);
        raw.c_cflag &= !(libc::CSIZE | libc::PARENB);
        raw.c_cflag |= libc::CS8;
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;

        if unsafe { libc::tcsetattr(tty_fd, libc::TCSAFLUSH, &raw) } != 0 {
            let err = io::Error::last_os_error();
            if owns_fd {
                unsafe { libc::close(tty_fd) };
            }
            return Err(err);
        }

        // Enter alt screen, hide cursor, clear screen.
        let mut out = io::stdout().lock();
        let _ = out.write_all(b"\x1b[?1049h\x1b[?25l\x1b[2J\x1b[H");
        let _ = out.flush();

        Ok(Self {
            tty_fd,
            owns_fd,
            orig,
        })
    }

    pub fn draw(&self, frame: &str) -> io::Result<()> {
        let mut buf = Vec::with_capacity(frame.len() + 256);
        buf.extend_from_slice(b"\x1b[H");
        for (idx, line) in frame.split('\n').enumerate() {
            if idx > 0 {
                buf.extend_from_slice(b"\r\n");
            }
            buf.extend_from_slice(line.as_bytes());
            buf.extend_from_slice(b"\x1b[K");
        }
        buf.extend_from_slice(b"\x1b[J");
        let mut out = io::stdout().lock();
        out.write_all(&buf)?;
        out.flush()
    }

    pub fn write_osc52(&self, text: &str) {
        let b64 = base64_encode(text.as_bytes());
        let seq = format!("\x1b]52;c;{}\x07", b64);
        let mut out = io::stdout().lock();
        let _ = out.write_all(seq.as_bytes());
        let _ = out.flush();
    }

    /// Wait for a key, for data on `wake`, or for the timeout.
    pub fn poll_key(
        &self,
        timeout: Duration,
        wake: Option<&UnixStream>,
    ) -> io::Result<Option<Key>> {
        // poll ignores a negative descriptor.
        let mut pfds = [self.tty_fd, wake.map_or(-1, |w| w.as_raw_fd())].map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        });
        let ms = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                return Ok(None);
            }
            return Err(err);
        }
        if rc == 0 || (pfds[0].revents & libc::POLLIN) == 0 {
            return Ok(None);
        }

        let mut b = [0u8; 16];
        let n = unsafe { libc::read(self.tty_fd, b.as_mut_ptr() as *mut libc::c_void, b.len()) };
        if n <= 0 {
            return Ok(None);
        }
        Ok(decode_key(&b[..n as usize]))
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        let mut out = io::stdout().lock();
        let _ = out.write_all(b"\x1b[?25h\x1b[?1049l");
        let _ = out.flush();
        unsafe {
            libc::tcsetattr(self.tty_fd, libc::TCSAFLUSH, &self.orig);
            if self.owns_fd {
                libc::close(self.tty_fd);
            }
        }
    }
}

pub fn decode_key(bytes: &[u8]) -> Option<Key> {
    if bytes.is_empty() {
        return None;
    }
    match bytes[0] {
        0x03 => Some(Key::CtrlC),
        0x02 => Some(Key::CtrlB),
        0x04 => Some(Key::CtrlD),
        0x06 => Some(Key::CtrlF),
        b'\r' | b'\n' => Some(Key::Enter),
        0x7f | 0x08 => Some(Key::Backspace),
        0x1b => {
            if bytes.len() == 1 {
                return Some(Key::Esc);
            }
            if bytes[1] == b'[' || bytes[1] == b'O' {
                match bytes.get(2).copied() {
                    Some(b'A') => Some(Key::Up),
                    Some(b'B') => Some(Key::Down),
                    Some(b'C') => Some(Key::Right),
                    Some(b'D') => Some(Key::Left),
                    Some(b'H') => Some(Key::Home),
                    Some(b'F') => Some(Key::End),
                    Some(b'1') | Some(b'7') if bytes.get(3) == Some(&b'~') => Some(Key::Home),
                    Some(b'4') | Some(b'8') if bytes.get(3) == Some(&b'~') => Some(Key::End),
                    Some(b'3') if bytes.get(3) == Some(&b'~') => Some(Key::Delete),
                    Some(b'5') if bytes.get(3) == Some(&b'~') => Some(Key::PgUp),
                    Some(b'6') if bytes.get(3) == Some(&b'~') => Some(Key::PgDown),
                    _ => Some(Key::Esc),
                }
            } else {
                Some(Key::Esc)
            }
        }
        _ => {
            if let Ok(s) = std::str::from_utf8(bytes) {
                s.chars().next().map(Key::Char)
            } else {
                None
            }
        }
    }
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}
