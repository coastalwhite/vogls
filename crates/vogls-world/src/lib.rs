use ::std::io;
use ::std::path::Path;
use core::fmt;

use self::file::FileOpenOptions;

pub mod file;
#[cfg(feature = "std")]
pub mod std;

#[derive(Debug)]
pub enum WorldError {
    Io(io::Error),
}

impl From<io::Error> for WorldError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl fmt::Display for WorldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(f),
        }
    }
}

impl ::std::error::Error for WorldError {}

pub type WorldResult<T> = ::std::result::Result<T, WorldError>;

/// Dynamic container for the operating environment of Vogls.
///
/// This trait handles all interaction with the operating system which allows operations to be
/// shimmed. As such, the trait is useful when sandboxing or embedding into environments that don't
/// use the typical OS primitives.
///
/// The typical standard [`World`] is the [`StdWorld`][std::StdWorld], which dispatches all
/// operations to the normal OS primitives.
pub trait World {
    /// Get a handle to the standard output stream.
    fn stdout(&mut self) -> Box<dyn io::Write>;

    /// Get a handle to the standard error stream.
    fn stderr(&mut self) -> Box<dyn io::Write>;

    /// Get a handle to the standard input stream.
    fn stdin(&mut self) -> Box<dyn io::Read>;

    /// Open the file at `path` with the given `options`.
    fn file_open(
        &mut self,
        path: &'_ Path,
        options: FileOpenOptions,
    ) -> WorldResult<Box<dyn WorldFile>>;

    /// Convenience method to read the file at `path` into a `String`.
    fn read_to_string(&mut self, path: &'_ Path) -> WorldResult<String> {
        let mut file = self.file_open(path, FileOpenOptions::READ)?;
        let mut buf = String::new();
        let result = file.read_to_string(&mut buf);
        file.close()?;
        result?;
        Ok(buf)
    }

    /// Convenience method to read the file at `path` into a byte vector.
    fn read(&mut self, path: &'_ Path) -> WorldResult<Vec<u8>> {
        let mut file = self.file_open(path, FileOpenOptions::READ)?;
        let mut buf = Vec::new();
        let result = file.read_to_end(&mut buf);
        file.close()?;
        result?;
        Ok(buf)
    }

    /// Writer for warnings.
    ///
    /// By default, this outputs into the stderr with a `WARNING: ` prefix.
    fn runtime_warn(&mut self) -> WorldResult<Box<dyn io::Write>> {
        let mut stderr = self.stderr();
        stderr.write_all(b"WARNING: ")?;
        Ok(stderr)
    }

    fn plusargs(&self) -> &[String];
}

/// An open file, handed out by [`World::file_open`].
pub trait WorldFile: io::Read + io::Write + Send {
    /// Close the file, reporting any error the close gives.
    fn close(self: Box<Self>) -> io::Result<()> {
        Ok(())
    }
}

/// A stub environment that never performs any IO or operating system calls.
///
/// - File opens always fail.
/// - Standard output and error writes succeed, but are directed no where.
/// - Standard input is empty.
#[derive(Default)]
pub struct NeverWorld;

impl World for NeverWorld {
    fn stdout(&mut self) -> Box<dyn io::Write> {
        Box::new(io::sink())
    }

    fn stderr(&mut self) -> Box<dyn io::Write> {
        Box::new(io::sink())
    }

    fn stdin(&mut self) -> Box<dyn io::Read> {
        Box::new(io::empty())
    }

    fn file_open(
        &mut self,
        _path: &'_ Path,
        _options: FileOpenOptions,
    ) -> WorldResult<Box<dyn WorldFile>> {
        Err(WorldError::Io(io::Error::from(io::ErrorKind::NotFound)))
    }

    fn plusargs(&self) -> &[String] {
        &[]
    }
}

impl NeverWorld {
    pub const fn new() -> Self {
        Self
    }
}
