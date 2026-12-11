use std::borrow::Cow;
use std::fs::File;
use std::io::{self, Cursor, stderr, stdin, stdout};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::file::FileOpenOptions;
use crate::{World, WorldFile, WorldResult};

impl WorldFile for File {
    fn close(self: Box<Self>) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::fd::IntoRawFd;
            let fd = self.into_raw_fd();

            // SAFETY:
            // - `fd` originates from `File::into_raw_fd`. Therefore, fd has sole ownership over this
            //   file descriptor.
            // - After this function, this file descriptor is gone and therefore it is closed exactly
            //   once.
            let close_result = unsafe { libc::close(fd) };

            // @NOTE: We don't retry closing ever. If it asks for a retry, just return an error.
            match close_result {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            }
        }

        // @NOTE: `into_raw_fd` is not available on Windows.
        #[cfg(not(unix))]
        {
            drop(self);
            Ok(())
        }
    }
}

/// Representation of the [`World`] that dispatches to standard operating system primitives.
#[derive(Default, Clone)]
pub struct StdWorld {
    pub plusargs: Vec<String>,

    /// Directory relative paths are resolved against, or the process's own when `None`.
    cwd: Option<PathBuf>,
}

impl StdWorld {
    pub const fn new() -> Self {
        Self {
            plusargs: Vec::new(),
            cwd: None,
        }
    }

    pub fn set_current_dir(&mut self, path: impl Into<PathBuf>) {
        self.cwd = Some(path.into());
    }

    /// `path`, resolved against the current directory if it is relative.
    fn resolve<'a>(&self, path: &'a Path) -> Cow<'a, Path> {
        match self.cwd.as_ref() {
            Some(cwd) if !path.is_absolute() => Cow::Owned(cwd.join(path)),
            _ => Cow::Borrowed(path),
        }
    }
}

impl World for StdWorld {
    fn stdout(&mut self) -> Box<dyn io::Write> {
        Box::new(stdout().lock())
    }

    fn stderr(&mut self) -> Box<dyn io::Write> {
        Box::new(stderr().lock())
    }

    fn stdin(&mut self) -> Box<dyn io::Read> {
        Box::new(stdin().lock())
    }

    fn file_open(
        &mut self,
        path: &'_ Path,
        options: FileOpenOptions,
    ) -> WorldResult<Box<dyn WorldFile>> {
        let file = std::fs::OpenOptions::new()
            .read(options.contains(FileOpenOptions::READ))
            .write(options.contains(FileOpenOptions::WRITE))
            .create(options.contains(FileOpenOptions::CREATE))
            .create_new(options.contains(FileOpenOptions::CREATE_NEW))
            .append(options.contains(FileOpenOptions::APPEND))
            .truncate(options.contains(FileOpenOptions::TRUNCATE))
            .open(self.resolve(path))?;
        Ok(Box::new(file))
    }

    fn read_to_string(&mut self, path: &'_ Path) -> WorldResult<String> {
        Ok(std::fs::read_to_string(self.resolve(path))?)
    }

    fn read(&mut self, path: &'_ Path) -> WorldResult<Vec<u8>> {
        Ok(std::fs::read(self.resolve(path))?)
    }

    fn plusargs(&self) -> &[String] {
        self.plusargs.as_slice()
    }
}

#[derive(Default, Clone)]
pub struct IoWriteCapture {
    inner: Arc<Mutex<Vec<u8>>>,
}
#[derive(Default, Clone)]
pub struct IoReadCapture {
    inner: Arc<Mutex<Cursor<Vec<u8>>>>,
}

impl IoWriteCapture {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn read_to_string(&mut self) -> Result<String, std::str::Utf8Error> {
        let buf = self.inner.lock().unwrap();
        std::str::from_utf8(buf.as_slice()).map(From::from)
    }

    /// A copy of everything written so far.
    pub fn to_bytes(&self) -> Vec<u8> {
        self.inner.lock().unwrap().clone()
    }

    /// Take everything written so far, leaving the capture empty.
    pub fn take_bytes(&self) -> Vec<u8> {
        std::mem::take(&mut *self.inner.lock().unwrap())
    }
}

impl IoReadCapture {
    pub fn from_buffer(buffer: Vec<u8>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Cursor::new(buffer))),
        }
    }
}

impl io::Write for IoWriteCapture {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.lock().unwrap().write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl io::Read for IoReadCapture {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.lock().unwrap().read(buf)
    }
}

/// Representation of the [`World`] that dispatches to standard operating system primitives, but
/// captures standard output, error and input streams.
#[derive(Default)]
pub struct StdWorldCaptured {
    inner: StdWorld,
    pub stdout: IoWriteCapture,
    pub stderr: IoWriteCapture,
    pub stdin: IoReadCapture,
}

impl StdWorldCaptured {
    pub fn set_current_dir(&mut self, path: impl Into<PathBuf>) {
        self.inner.set_current_dir(path)
    }

    /// Sets the plusargs, given without their leading `+`.
    pub fn set_plusargs(&mut self, plusargs: Vec<String>) {
        self.inner.plusargs = plusargs;
    }
}

impl World for StdWorldCaptured {
    fn stdout(&mut self) -> Box<dyn io::Write> {
        Box::new(self.stdout.clone())
    }

    fn stderr(&mut self) -> Box<dyn io::Write> {
        Box::new(self.stderr.clone())
    }

    fn stdin(&mut self) -> Box<dyn io::Read> {
        Box::new(self.stdin.clone())
    }

    fn file_open(
        &mut self,
        path: &'_ Path,
        options: FileOpenOptions,
    ) -> WorldResult<Box<dyn WorldFile>> {
        self.inner.file_open(path, options)
    }

    fn read_to_string(&mut self, path: &'_ Path) -> WorldResult<String> {
        self.inner.read_to_string(path)
    }

    fn read(&mut self, path: &'_ Path) -> WorldResult<Vec<u8>> {
        self.inner.read(path)
    }

    fn plusargs(&self) -> &[String] {
        self.inner.plusargs()
    }
}
