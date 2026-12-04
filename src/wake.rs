//! Wake the terminal event loop after publishing a background result. The UI
//! remains the only reader of terminal input, including during graphics queries.
use crate::img::terminal::PickerProbe;
use ratatui_image::picker::Picker;
use std::{io, time::Duration};

#[derive(Clone, Default)]
pub(crate) struct Wake {
    #[cfg(unix)]
    inner: Option<std::sync::Arc<unix::WakeFd>>,
    #[cfg(windows)]
    inner: Option<std::sync::Arc<windows::WakeEvent>>,
}

impl Wake {
    pub fn new() -> Self {
        Self {
            #[cfg(unix)]
            inner: unix::WakeFd::new().ok().map(std::sync::Arc::new),
            #[cfg(windows)]
            inner: windows::WakeEvent::new().ok().map(std::sync::Arc::new),
        }
    }

    pub fn notify(&self) {
        #[cfg(any(unix, windows))]
        if let Some(fd) = &self.inner {
            fd.notify();
        }
    }

    pub fn poll(
        &self,
        input: &mut PickerProbe,
        picker: &mut Option<Picker>,
        timeout: Duration,
    ) -> io::Result<bool> {
        #[cfg(unix)]
        if let Some(fd) = &self.inner
            && !timeout.is_zero()
            && !input.has_input_deadline()
        {
            // A nonblocking foreground probe may have buffered multiple keys
            // or an ambiguous Escape. Give the parser its 20ms escape window
            // even when a partial sequence emptied the kernel's input queue.
            const ESCAPE_WAIT: Duration = Duration::from_millis(21);
            let mut wait = timeout;
            if let Some(probed) = input.last_input_probe.take() {
                if input.poll_input(Duration::ZERO, picker)? {
                    return Ok(true);
                }
                if let Some(left) = ESCAPE_WAIT.checked_sub(probed.elapsed()) {
                    input.last_input_probe = Some(probed);
                    wait = wait.min(left);
                }
            }
            if fd.wait(wait)? {
                return input.poll(timeout.min(ESCAPE_WAIT), picker);
            }
            return input.poll_input(Duration::ZERO, picker);
        }
        #[cfg(windows)]
        if let Some(event) = &self.inner
            && !timeout.is_zero()
        {
            if input.poll(Duration::ZERO, picker)? {
                return Ok(true);
            }
            event.wait(timeout)?;
            return input.poll(Duration::ZERO, picker);
        }
        input.poll(timeout, picker)
    }
}

#[cfg(windows)]
mod windows {
    use std::{
        fs::File,
        io,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        time::Duration,
    };
    use windows_sys::Win32::{
        Foundation::WAIT_FAILED,
        System::Threading::{CreateEventW, SetEvent, WaitForMultipleObjects},
    };

    pub(super) struct WakeEvent {
        console: File,
        event: OwnedHandle,
    }

    impl WakeEvent {
        pub(super) fn new() -> io::Result<Self> {
            let console = File::open("CONIN$")?;
            // An auto-reset event coalesces notifications until the UI wakes.
            let handle = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(Self {
                console,
                event: unsafe { OwnedHandle::from_raw_handle(handle) },
            })
        }

        pub(super) fn notify(&self) {
            unsafe {
                SetEvent(self.event.as_raw_handle());
            }
        }

        pub(super) fn wait(&self, timeout: Duration) -> io::Result<()> {
            let handles = [self.console.as_raw_handle(), self.event.as_raw_handle()];
            let millis = timeout
                .as_nanos()
                .div_ceil(1_000_000)
                .min(u128::from(u32::MAX - 1)) as u32;
            if unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, millis) } == WAIT_FAILED {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }
}

#[cfg(unix)]
mod unix {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use std::{
        fs::File,
        io::{self, Read, Write},
        os::unix::net::UnixStream,
        sync::atomic::{AtomicBool, Ordering},
        time::Duration,
    };

    pub(super) struct WakeFd {
        tty: File,
        reader: UnixStream,
        writer: UnixStream,
        pending: AtomicBool,
        resize: signal_hook::SigId,
    }

    impl WakeFd {
        pub(super) fn new() -> io::Result<Self> {
            use std::{io::IsTerminal, os::fd::AsFd};
            let tty = if io::stdin().is_terminal() {
                File::from(io::stdin().as_fd().try_clone_to_owned()?)
            } else {
                File::open("/dev/tty")?
            };
            let (reader, writer) = UnixStream::pair()?;
            reader.set_nonblocking(true)?;
            writer.set_nonblocking(true)?;
            let resize =
                signal_hook::low_level::pipe::register(signal_hook::consts::SIGWINCH, writer.try_clone()?)?;
            Ok(Self {
                tty,
                reader,
                writer,
                pending: AtomicBool::new(false),
                resize,
            })
        }

        pub(super) fn notify(&self) {
            if !self.pending.swap(true, Ordering::AcqRel) {
                let _ = (&self.writer).write(&[1]);
            }
        }

        pub(super) fn wait(&self, timeout: Duration) -> io::Result<bool> {
            let mut fds = [
                PollFd::new(&self.tty, PollFlags::IN),
                PollFd::new(&self.reader, PollFlags::IN),
            ];
            let duration = Timespec::try_from(timeout).unwrap_or_default();
            match poll(&mut fds, Some(&duration)) {
                Err(rustix::io::Errno::INTR) => return Ok(false),
                res => {
                    res?;
                }
            }
            if !fds[1].revents().is_empty() {
                let _ = (&self.reader).read(&mut [0; 128]);
                self.pending.store(false, Ordering::Release);
            }
            Ok(!fds[0].revents().is_empty())
        }
    }

    impl Drop for WakeFd {
        fn drop(&mut self) {
            signal_hook::low_level::unregister(self.resize);
        }
    }
}
