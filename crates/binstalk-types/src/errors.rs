//! Error handling shared by binstalk crates, built on [`exn`].
//!
//! Most errors are never inspected, only reported, so functions return the
//! type-erased [`Result`] and `?` converts any [`std::error::Error`] or
//! [`Exn<E>`] into it while recording the caller location.
//!
//! Context is added with `.or_raise_msg(format_args!(...))`; errors that callers
//! do recover from keep their own type and are looked up with
//! [`FrameExt::find`].

use std::{
    error::Error as StdError,
    fmt, io,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use compact_str::{CompactString, ToCompactString};

pub use exn::{self, ErrorExt, Exn, Frame, IteratorExt, bail, ensure};

/// A type-erased tree of errors.
pub type Error = Exn;

/// `Result` with a type-erased [`Error`] by default.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Add context to the error of a [`Result`], returning the type-erased [`Result`].
///
/// Unlike [`exn::ResultExt`], the result is always type-erased, so it can be
/// returned directly from a function returning [`Result`].
pub trait ResultExt<T>: Sized {
    /// Raise the error of `self` as a child of `err()`.
    ///
    /// `err` is only called on error, use it when creating the parent error
    /// costs something.
    fn or_raise_else<A, F>(self, err: F) -> Result<T>
    where
        A: StdError + Send + Sync + 'static,
        F: FnOnce() -> A;

    /// Raise the error of `self` as a child of `err`.
    ///
    /// Use it when `err` is free to create, e.g. an `Exit` code.
    fn or_raise_err<A>(self, err: A) -> Result<T>
    where
        A: StdError + Send + Sync + 'static;

    /// Raise the error of `self` as a child of a [`Message`] of `msg`, only
    /// formatted on error, e.g. `.or_raise_msg(format_args!("Failed to read {}", path.display()))`.
    #[track_caller]
    fn or_raise_msg(self, msg: fmt::Arguments<'_>) -> Result<T> {
        self.or_raise_else(|| Message::from_args(msg))
    }

    /// Raise the error of `self` as a child of a [`Message`] of `msg`.
    #[track_caller]
    fn or_raise_simple_msg(self, msg: &'static str) -> Result<T> {
        self.or_raise_err(Message::from_static(msg))
    }
}

impl<T, E> ResultExt<T> for std::result::Result<T, E>
where
    Error: From<E>,
{
    #[track_caller]
    fn or_raise_else<A, F>(self, err: F) -> Result<T>
    where
        A: StdError + Send + Sync + 'static,
        F: FnOnce() -> A,
    {
        match self {
            Ok(v) => Ok(v),
            // `Error::from` (not `.into()`) so that the location of the
            // child is the caller's too.
            Err(e) => Err(Error::from(e).raise(err()).into()),
        }
    }

    #[track_caller]
    fn or_raise_err<A>(self, err: A) -> Result<T>
    where
        A: StdError + Send + Sync + 'static,
    {
        match self {
            Ok(v) => Ok(v),
            Err(e) => Err(Error::from(e).raise(err).into()),
        }
    }
}

/// Turn `None` into an error, returning the type-erased [`Result`].
pub trait OptionExt<T>: Sized {
    fn ok_or_raise_else<A, F>(self, err: F) -> Result<T>
    where
        A: StdError + Send + Sync + 'static,
        F: FnOnce() -> A;

    /// Turn `None` into a [`Message`] of `msg`, only formatted if `None`.
    #[track_caller]
    fn ok_or_raise_msg(self, msg: fmt::Arguments<'_>) -> Result<T> {
        self.ok_or_raise_else(|| Message::from_args(msg))
    }

    /// Turn `None` into a [`Message`] of `msg`.
    #[track_caller]
    fn ok_or_raise_simple_msg(self, msg: &'static str) -> Result<T> {
        self.ok_or_raise_else(|| Message::from_static(msg))
    }
}

impl<T> OptionExt<T> for Option<T> {
    #[track_caller]
    fn ok_or_raise_else<A, F>(self, err: F) -> Result<T>
    where
        A: StdError + Send + Sync + 'static,
        F: FnOnce() -> A,
    {
        match self {
            Some(v) => Ok(v),
            None => Err(Exn::from(err())),
        }
    }
}

/// A plain-text error, used to add context to an error tree.
///
/// Create it with [`message!`](crate::message).
#[derive(Clone, Debug)]
pub struct Message {
    message: CompactString,
    help: Option<CompactString>,
}

impl Message {
    pub fn new(message: impl Into<CompactString>) -> Self {
        Self {
            message: message.into(),
            help: None,
        }
    }

    /// Create from a `&'static str`, usable in `const`.
    pub const fn from_static(message: &'static str) -> Self {
        Self {
            message: CompactString::const_new(message),
            help: None,
        }
    }

    /// Create from [`format_args!`], without allocation for a string literal.
    pub fn from_args(args: fmt::Arguments<'_>) -> Self {
        Self::new(match args.as_str() {
            Some(s) => CompactString::const_new(s),
            None => args.to_compact_string(),
        })
    }

    /// Attach a hint on how to fix the error, shown as `help:` when rendered.
    pub fn with_help(mut self, help: impl Into<CompactString>) -> Self {
        self.help = Some(help.into());
        self
    }

    pub fn help(&self) -> Option<&str> {
        self.help.as_deref()
    }
}

impl fmt::Display for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl StdError for Message {}

#[doc(hidden)]
pub const fn __has_brace(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            return true;
        }
        i += 1;
    }
    false
}

/// Create a [`Message`] with the syntax of [`format!`].
#[macro_export]
macro_rules! message {
    // A literal without `{` has nothing to format, so the `Message` is built
    // at compile time. With `{` it may capture variables, e.g. `"{path}"`.
    ($msg:literal $(,)?) => {{
        if const { $crate::errors::__has_brace($msg) } {
            $crate::errors::Message::from_args(::std::format_args!($msg))
        } else {
            const { $crate::errors::Message::from_static($msg) }
        }
    }};
    ($($arg:tt)*) => {
        $crate::errors::Message::from_args(::std::format_args!($($arg)*))
    };
}

/// Walk the tree of an error, implemented for [`Frame`] and [`Exn`].
pub trait FrameExt {
    /// The root frame of the tree.
    fn as_frame(&self) -> &Frame;

    /// Find the first error of type `T` in the tree, depth-first.
    fn find<T: StdError + 'static>(&self) -> Option<&T> {
        self.find_map(Some)
    }

    /// Whether the tree has an error of type `T`.
    fn contains<T: StdError + 'static>(&self) -> bool {
        self.find::<T>().is_some()
    }

    /// Whether the tree has an error of type `T` for which `f` returns true.
    fn any<T: StdError + 'static>(&self, mut f: impl FnMut(&T) -> bool) -> bool {
        self.find_map(|err| f(err).then_some(())).is_some()
    }

    /// Find the first error of type `T` in the tree (depth-first, pre-order)
    /// for which `f` returns `Some`.
    fn find_map<'a, T, U>(&'a self, mut f: impl FnMut(&'a T) -> Option<U>) -> Option<U>
    where
        T: StdError + 'static,
    {
        fn inner<'a, T: StdError + 'static, U>(
            frame: &'a Frame,
            f: &mut dyn FnMut(&'a T) -> Option<U>,
        ) -> Option<U> {
            frame
                .error()
                .downcast_ref::<T>()
                .and_then(&mut *f)
                .or_else(|| frame.children().iter().find_map(|child| inner(child, f)))
        }

        inner(self.as_frame(), &mut f)
    }

    /// Display the error and its causes on one line, e.g. `a: b: c`, or
    /// `a: [b; c]` if `a` has multiple children.
    ///
    /// Unlike the `Debug` output of [`Exn`], it contains no source locations.
    fn display_chain(&self) -> impl fmt::Display + '_ {
        DisplayChain(self.as_frame())
    }
}

impl FrameExt for Frame {
    fn as_frame(&self) -> &Frame {
        self
    }
}

impl<E: StdError + Send + Sync + 'static + ?Sized> FrameExt for Exn<E> {
    fn as_frame(&self) -> &Frame {
        self.frame()
    }
}

struct DisplayChain<'a>(&'a Frame);

impl fmt::Display for DisplayChain<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.0.error(), f)?;
        match self.0.children() {
            [] => Ok(()),
            [child] => write!(f, ": {}", DisplayChain(child)),
            children => {
                f.write_str(": [")?;
                for (i, child) in children.iter().enumerate() {
                    if i != 0 {
                        f.write_str("; ")?;
                    }
                    fmt::Display::fmt(&DisplayChain(child), f)?;
                }
                f.write_str("]")
            }
        }
    }
}

/// Carries an [`Error`] through an [`io::Error`], e.g. through an
/// [`AsyncRead`](https://docs.rs/tokio/latest/tokio/io/trait.AsyncRead.html)
/// adapter, so that [`from_io`] can recover the whole tree.
///
/// Look for it with [`downcast_into_exn`] in an error that has the [`io::Error`].
pub struct IoCarrier(Arc<Error>);

impl fmt::Debug for IoCarrier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

impl fmt::Display for IoCarrier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl StdError for IoCarrier {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.0.frame().source()
    }
}

/// Wrap `err` in an [`io::Error`], to be recovered by [`from_io`].
///
/// An [`io::Error`] is returned as it is, and so is one that [`from_io`]
/// turned into an [`Error`] without anything raised on it since. An
/// [`io::Error`] that entered otherwise, e.g. by `?`, and is the sole error,
/// is rebuilt if it is an OS error or only an [`io::ErrorKind`]. Any other is
/// wrapped, with the [`io::ErrorKind`] of the first [`io::Error`] down the
/// chain of sole children.
#[track_caller]
pub fn into_io<E: 'static>(err: E) -> io::Error
where
    Error: From<E>,
{
    match castaway::cast!(err, io::Error) {
        Ok(err) => err,
        Err(err) => {
            let err = Error::from(err);
            if let Some(slot) = err.downcast_ref::<IoSlot>()
                && let Some(io_err) = slot.lock().take()
            {
                return io_err;
            }
            if err.frame().children().is_empty()
                && let Some(io_err) = err.downcast_ref::<io::Error>().and_then(rebuild_io)
            {
                return io_err;
            }
            io::Error::new(io_kind(err.frame()), IoCarrier(Arc::new(err)))
        }
    }
}

/// An equal [`io::Error`], if `err` is an OS error or only an
/// [`io::ErrorKind`].
fn rebuild_io(err: &io::Error) -> Option<io::Error> {
    if let Some(code) = err.raw_os_error() {
        return Some(io::Error::from_raw_os_error(code));
    }
    if err.get_ref().is_some() {
        return None;
    }
    // One with a static message, e.g. from `write_all`, has no `get_ref()`
    // either, only its message tells it apart.
    let simple = io::Error::from(err.kind());
    (simple.to_string() == err.to_string()).then_some(simple)
}

fn io_kind(mut frame: &Frame) -> io::ErrorKind {
    loop {
        let err = frame.error();
        if let Some(err) = err.downcast_ref::<io::Error>() {
            break err.kind();
        }
        if let Some(kind) = err
            .downcast_ref::<IoSlot>()
            .and_then(|slot| Some(slot.lock().as_ref()?.kind()))
        {
            break kind;
        }
        match frame.children() {
            [child] => frame = child,
            _ => break io::ErrorKind::Other,
        }
    }
}

/// Holds an [`io::Error`] that is not an OS error, which can't be rebuilt from
/// its parts, for [`into_io`] to take it back.
///
/// Unlike an [`io::Error`] frame, it is not found by [`FrameExt::find`].
struct IoSlot(Mutex<Option<io::Error>>);

impl IoSlot {
    fn lock(&self) -> MutexGuard<'_, Option<io::Error>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl fmt::Debug for IoSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &*self.lock() {
            Some(err) => fmt::Debug::fmt(err, f),
            None => Ok(()),
        }
    }
}

impl fmt::Display for IoSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &*self.lock() {
            Some(err) => fmt::Display::fmt(err, f),
            None => Ok(()),
        }
    }
}

/// Its sources are children of its frame, as [`Exn::new`] makes them.
impl StdError for IoSlot {}

/// A source of an [`io::Error`] held by an [`IoSlot`], as text like
/// [`Exn::new`] keeps sources.
#[derive(Debug)]
struct IoSource(String);

impl fmt::Display for IoSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl StdError for IoSource {}

/// Recover the [`Error`] wrapped by [`into_io`], or wrap `err` itself, so
/// that [`into_io`] gives it back as it is.
///
/// An OS error stays an [`io::Error`] frame, found by [`FrameExt::find`].
#[track_caller]
pub fn from_io(err: io::Error) -> Error {
    let err = match err.downcast::<IoCarrier>() {
        Ok(IoCarrier(err)) => return unwrap_carried(err),
        Err(err) => err,
    };
    if err.raw_os_error().is_some() {
        return Exn::from(err);
    }

    let sources = io_sources(&err);
    let slot = IoSlot(Mutex::new(Some(err)));
    match sources {
        Some(child) => child.raise(slot).into(),
        None => Exn::from(slot),
    }
}

/// The sources of `err` as a chain of [`IoSource`] frames, for the children of
/// an [`IoSlot`].
///
/// [`Exn::new`] turns the [`source()`](StdError::source) chain of an error
/// into its children. An [`IoSlot`] has no `source()`, as it can't lend out
/// the [`io::Error`] behind its lock, so the children are built here the same
/// way, and the causes are still printed.
#[track_caller]
fn io_sources(err: &dyn StdError) -> Option<Error> {
    let source = err.source()?;
    let text = IoSource(source.to_string());
    Some(match io_sources(source) {
        Some(child) => child.raise(text).into(),
        None => Exn::from(text),
    })
}

/// Recover the [`Error`] wrapped by [`into_io`] from an `err` that only lends out
/// the errors it has, or return `err` if `downcast` doesn't find one.
///
/// `downcast` is e.g. the `downcast_any_ref` of an error of gix.
#[track_caller]
pub fn downcast_into_exn<E>(
    err: E,
    downcast: impl FnOnce(&E) -> Option<&IoCarrier>,
) -> Result<Error, E> {
    let Some(IoCarrier(carried)) = downcast(&err) else {
        return Err(err);
    };
    let carried = Arc::clone(carried);
    // It has the only other reference.
    drop(err);
    Ok(unwrap_carried(carried))
}

/// Only the text of `err` is left if something else still refers to it.
#[track_caller]
fn unwrap_carried(err: Arc<Error>) -> Error {
    Arc::try_unwrap(err).unwrap_or_else(|err| Exn::from(IoCarrier(err)))
}

/// [`into_io`] as a method.
pub trait IntoIo {
    fn into_io(self) -> io::Error;
}

impl<E: 'static> IntoIo for E
where
    Error: From<E>,
{
    #[track_caller]
    fn into_io(self) -> io::Error {
        into_io(self)
    }
}

/// [`from_io`] as a method, of an [`io::Error`] or its [`io::Result`].
pub trait IntoExn {
    type Output;

    fn into_exn(self) -> Self::Output;
}

impl IntoExn for io::Error {
    type Output = Error;

    #[track_caller]
    fn into_exn(self) -> Error {
        from_io(self)
    }
}

impl<T> IntoExn for io::Result<T> {
    type Output = Result<T>;

    #[track_caller]
    fn into_exn(self) -> Result<T> {
        match self {
            Ok(v) => Ok(v),
            Err(err) => Err(from_io(err)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Kind;

    impl fmt::Display for Kind {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("kind")
        }
    }

    impl StdError for Kind {}

    #[derive(Debug)]
    struct Wrapper(Kind);

    impl fmt::Display for Wrapper {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("wrapper")
        }
    }

    impl StdError for Wrapper {
        fn source(&self) -> Option<&(dyn StdError + 'static)> {
            Some(&self.0)
        }
    }

    #[test]
    fn display_chain_one_line() {
        let err: Error = io::Error::other("c")
            .raise()
            .raise(Message::new("b"))
            .raise(Message::new("a"))
            .into();
        assert_eq!(err.display_chain().to_string(), "a: b: c");
    }

    #[test]
    fn find_and_io_round_trip() {
        let err: Error = Kind.raise().raise(crate::message!("context {}", 1)).into();
        assert!(from_io(into_io(err)).contains::<Kind>());

        // `io::Error -> Error -> io::Error` gives back the same `io::Error`.
        let os = io::Error::from_raw_os_error(2);
        let back = into_io(from_io(io::Error::from_raw_os_error(2)));
        assert_eq!(back.raw_os_error(), Some(2));
        assert_eq!(back.to_string(), os.to_string());
        let back = into_io(from_io(io::Error::from(io::ErrorKind::WouldBlock)));
        assert_eq!(back.kind(), io::ErrorKind::WouldBlock);
        assert!(back.get_ref().is_none());

        let inner = io::Error::new(io::ErrorKind::NotFound, Kind);
        let inner_ptr = inner.get_ref().unwrap() as *const _ as *const ();
        let err = from_io(inner);
        assert_eq!(err.to_string(), "kind");
        let back = into_io(err);
        assert_eq!(back.kind(), io::ErrorKind::NotFound);
        let back_ptr = back.get_ref().unwrap() as *const _ as *const ();
        assert_eq!(back_ptr, inner_ptr, "the same boxed error");

        // An `io::Error` that entered by `?` is rebuilt if it is only a kind,
        // but not if it has a static message or anything raised on it.
        let back = into_io(Error::from(io::Error::from(io::ErrorKind::WouldBlock)));
        assert!(back.get_ref().is_none());
        assert_eq!(back.kind(), io::ErrorKind::WouldBlock);
        let mut empty = [0u8; 0];
        let write_zero = io::Write::write_all(&mut &mut empty[..], b"x").unwrap_err();
        let msg = write_zero.to_string();
        let back = into_io(Error::from(write_zero));
        assert_eq!(back.kind(), io::ErrorKind::WriteZero);
        assert_eq!(back.to_string(), msg);
        assert!(back.get_ref().is_some(), "carried, not rebuilt");
        let raised = [Error::from(io::Error::from_raw_os_error(2))]
            .into_iter()
            .raise(io::Error::from(io::ErrorKind::Other));
        assert!(into_io(Error::from(raised)).get_ref().is_some());

        // With an error raised on it, it is carried with the kind under it.
        let err = from_io(io::Error::new(io::ErrorKind::Interrupted, "gone"))
            .raise(crate::message!("context"));
        let io_err = into_io(Error::from(err));
        assert_eq!(io_err.kind(), io::ErrorKind::Interrupted);
        assert_eq!(io_err.to_string(), "context");
        assert_eq!(from_io(io_err).display_chain().to_string(), "context: gone");
        assert_eq!(into_io(Kind.raise()).kind(), io::ErrorKind::Other);

        // From an error that only lends out what it has.
        fn downcast(err: &io::Error) -> Option<&IoCarrier> {
            err.get_ref()?.downcast_ref()
        }
        let io_err = into_io(Error::from(Kind.raise().raise(Message::new("context"))));
        let err = downcast_into_exn(io_err, downcast).unwrap();
        assert!(err.contains::<Kind>());
        assert!(downcast_into_exn(io::Error::other("a"), downcast).is_err());

        // Sources of a held `io::Error` are its children, as with `Exn::new`.
        let nested = io::Error::other(Wrapper(Kind));
        assert_eq!(
            from_io(nested).display_chain().to_string(),
            Exn::new(io::Error::other(Wrapper(Kind)))
                .display_chain()
                .to_string()
        );

        // A literal with `{` may capture variables.
        let path = "some/path";
        assert_eq!(crate::message!("{path}").to_string(), "some/path");
        assert_eq!(crate::message!("{{}}").to_string(), "{}");

        // A long string literal is borrowed, a short one is inlined, neither allocates.
        let msg = crate::message!("a string literal longer than 24 bytes");
        assert_eq!(
            msg.message.as_static_str(),
            Some("a string literal longer than 24 bytes")
        );
    }
}
