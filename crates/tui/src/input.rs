#[cfg(unix)]
use std::{
    io,
    os::fd::AsFd,
    task::{Context, Poll},
};

#[cfg(unix)]
use nanocode_executor::signal::unix::{Signal, SignalKind, signal};
#[cfg(unix)]
use nanocode_executor::{Direction, Source};

#[cfg(unix)]
use crate::terminal;

#[cfg(windows)]
mod console;
mod event;
mod parse;

#[cfg(windows)]
pub use console::EventStream;

pub use event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, MediaKeyCode,
    ModifierKeyCode, MouseButton, MouseEvent, MouseEventKind,
};

#[cfg(unix)]
const TTY_BUFFER_BYTES: usize = 1_024;

#[cfg(unix)]
pub struct EventStream {
    input: Source<terminal::Tty>,
    resize: Signal,
    suspend: Signal,
    resume: Signal,
    parser: parse::Parser,
    bytes: Box<[u8; TTY_BUFFER_BYTES]>,
}

#[cfg(unix)]
impl EventStream {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            input: Source::new(terminal::tty()?)?,
            resize: signal(SignalKind::window_change())?,
            suspend: signal(SignalKind::from_raw(nanocode_sys::libc::SIGTSTP))?,
            resume: signal(SignalKind::from_raw(nanocode_sys::libc::SIGCONT))?,
            parser: parse::Parser::default(),
            bytes: Box::new([0; TTY_BUFFER_BYTES]),
        })
    }

    pub async fn next(&mut self) -> Option<io::Result<Event>> {
        std::future::poll_fn(|context| self.poll_next(context)).await
    }

    pub fn poll_next(&mut self, context: &mut Context<'_>) -> Poll<Option<io::Result<Event>>> {
        loop {
            if let Poll::Ready(event) = self.poll_job_control(context) {
                return Poll::Ready(Some(event));
            }
            if let Some(event) = self.parser.next_event() {
                return Poll::Ready(Some(Ok(event)));
            }
            match self.input.poll_ready(context, Direction::Read) {
                Poll::Ready(ready) => {
                    let fd = self.input.get_ref().as_fd();
                    match terminal::readable_now(fd) {
                        Ok(true) => {}
                        Ok(false) => {
                            self.input.clear(ready);
                            continue;
                        }
                        Err(error) => return Poll::Ready(Some(Err(error))),
                    }
                    match nanocode_sys::unix::read(fd, &mut self.bytes[..]) {
                        Ok(0) => return Poll::Ready(None),
                        Ok(count) => {
                            let more = count == TTY_BUFFER_BYTES;
                            self.parser.advance(&self.bytes[..count], more);
                            if !more {
                                self.input.clear(ready);
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            self.input.clear(ready);
                        }
                        Err(error) => return Poll::Ready(Some(Err(error))),
                    }
                    continue;
                }
                Poll::Pending => {}
            }
            if self.resize.poll_recv(context).is_ready() {
                return Poll::Ready(Some(resized()));
            }
            return Poll::Pending;
        }
    }

    fn poll_job_control(&mut self, context: &mut Context<'_>) -> Poll<io::Result<Event>> {
        if self.suspend.poll_recv(context).is_ready() {
            let stopped = terminal::stop();
            let _ = self.resume.poll_recv(context);
            return Poll::Ready(stopped.and_then(|()| resized()));
        }
        if self.resume.poll_recv(context).is_ready() {
            return Poll::Ready(terminal::refresh().and_then(|()| resized()));
        }
        Poll::Pending
    }
}

#[cfg(unix)]
fn resized() -> io::Result<Event> {
    terminal::size().map(|(columns, rows)| Event::Resize(columns, rows))
}
