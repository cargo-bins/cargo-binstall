//! Render an [`Error`] tree with miette.

use std::{error::Error as StdError, fmt, process::ExitCode};

use binstalk::errors::{Error, Exit, Frame, Message};
use binstalk_downloader::remote::{CloneFailed, HttpError};
use cargo_toml_workspace::Error as WorkspaceError;
use miette::{Diagnostic, LabeledSpan, Severity, SourceCode};
use ref_cast::RefCast;

/// The [`Exit`] of errors of other crates, which don't know it, more specific
/// than the one they are raised to.
fn specific_exit(frame: &Frame) -> Option<Exit> {
    let err = frame.error();
    if err.is::<CloneFailed>() {
        Some(Exit::Git)
    } else if err.is::<WorkspaceError>() {
        Some(Exit::LoadManifestFromWorkspace)
    } else if let Some(err) = err.downcast_ref::<HttpError>()
        && !err.is_not_found()
    {
        Some(Exit::Http)
    } else {
        None
    }
}

/// The exit code of `err`, by the first crate that failed if multiple did: the
/// outermost [`specific_exit`], else the [`Exit`], or 16 if there is neither.
pub fn exit_code(err: &Error) -> ExitCode {
    fn find(frame: &Frame) -> Option<Exit> {
        let in_children = || frame.children().iter().find_map(find);

        match frame.error().downcast_ref::<Exit>() {
            // It only tells which step failed, an error below it may tell why.
            Some(exit) => in_children().or(Some(*exit)),
            // Before what is below it: if a clone fails because of a request, it is
            // a failed clone.
            None => specific_exit(frame).or_else(in_children),
        }
    }

    find(err.frame()).map_or(16, Exit::code).into()
}

/// The [`Diagnostic`] of `err`, every frame of the tree becoming one.
pub fn diagnostic(err: &Error) -> &(dyn Diagnostic + 'static) {
    FrameDiagnostic::ref_cast(err.frame())
}

/// Renders `err` with miette's default handler, as [`miette::Report`] does.
pub fn report(err: &Error) -> impl fmt::Debug + '_ {
    struct Report<'a>(&'a Error);

    impl fmt::Debug for Report<'_> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            #[cfg(feature = "fancy-no-backtrace")]
            let handler = miette::MietteHandler::new();
            #[cfg(not(feature = "fancy-no-backtrace"))]
            let handler = miette::DebugReportHandler::new();
            miette::ReportHandler::debug(&handler, diagnostic(self.0), f)
        }
    }

    Report(err)
}

/// A [`Diagnostic`] view of one [`Frame`].
///
/// - An [`Exit`] frame provides the diagnostic code, and is merged with its
///   sole child if it is a [`Message`] without children, e.g. one created by
///   [`Exit::with`], to avoid printing two lines for one error.
/// - An error with a [`specific_exit`] provides the diagnostic code too.
/// - A [`Message`] provides the help.
/// - [`leon`] errors provide their own diagnostic, e.g. labels in the
///   template.
/// - A frame with a single child renders it as its cause, a frame with
///   multiple children renders each as a related report.
#[derive(RefCast)]
#[repr(transparent)]
struct FrameDiagnostic(Frame);

impl FrameDiagnostic {
    fn exit(&self) -> Option<Exit> {
        let exit = self.0.error().downcast_ref::<Exit>().copied();
        exit.or_else(|| specific_exit(&self.0))
    }

    /// The frame whose error describes this frame: the message of an
    /// [`Exit::with`] error, else this frame itself.
    fn describing(&self) -> &Frame {
        Exit::split_with(&self.0).map_or(&self.0, |(_, message)| message)
    }

    fn message(&self) -> Option<&Message> {
        self.describing().error().downcast_ref::<Message>()
    }

    /// The [`Diagnostic`] of this frame's own error, if it is a known one.
    fn own(&self) -> Option<&dyn Diagnostic> {
        let err = self.0.error();
        if let Some(err) = err.downcast_ref::<leon::ParseError>() {
            Some(err)
        } else if let Some(err) = err.downcast_ref::<leon::RenderError>() {
            Some(err)
        } else {
            None
        }
    }

    /// Children of this frame, skipping a sole child which repeats the message
    /// of this frame, e.g. an `io::Error` source of an error which already
    /// includes it in its message.
    fn children(&self) -> &[Frame] {
        let describing = self.describing();
        let mut children = describing.children();
        if let [_] = children {
            let message = describing.error().to_string();
            while let [child] = children {
                if child.error().to_string() != message {
                    break;
                }
                children = child.children();
            }
        }
        children
    }
}

impl FrameDiagnostic {
    fn sole_child(&self) -> Option<&Self> {
        match self.children() {
            [child] => Some(Self::ref_cast(child)),
            _ => None,
        }
    }

    /// Returns true if this frame has something other than its message to
    /// show.
    fn is_rich(&self) -> bool {
        self.code().is_some()
            || self.help().is_some()
            || self.labels().is_some()
            || self.children().len() > 1
    }

    /// Returns true if this frame, or any frame in its chain of sole children,
    /// is [rich](Self::is_rich).
    fn is_chain_rich(&self) -> bool {
        self.is_rich() || self.sole_child().is_some_and(Self::is_chain_rich)
    }
}

impl fmt::Debug for FrameDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

impl fmt::Display for FrameDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.describing().error(), f)
    }
}

impl StdError for FrameDiagnostic {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.sole_child().map(|child| child as &dyn StdError)
    }
}

impl Diagnostic for FrameDiagnostic {
    fn code<'a>(&'a self) -> Option<Box<dyn fmt::Display + 'a>> {
        match self.exit() {
            Some(exit) => Some(Box::new(exit.diagnostic_code())),
            None => self.own()?.code(),
        }
    }

    fn severity(&self) -> Option<Severity> {
        self.own()?.severity()
    }

    fn help<'a>(&'a self) -> Option<Box<dyn fmt::Display + 'a>> {
        if let Some(help) = self.message().and_then(Message::help) {
            Some(Box::new(help))
        } else if let Some(help) = self.exit().and_then(Exit::help) {
            Some(Box::new(help))
        } else {
            self.own()?.help()
        }
    }

    fn url<'a>(&'a self) -> Option<Box<dyn fmt::Display + 'a>> {
        self.own()?.url()
    }

    fn source_code(&self) -> Option<&dyn SourceCode> {
        self.own()?.source_code()
    }

    fn labels(&self) -> Option<Box<dyn Iterator<Item = LabeledSpan> + '_>> {
        self.own()?.labels()
    }

    fn diagnostic_source(&self) -> Option<&dyn Diagnostic> {
        // Only render the cause as a nested report if there is something
        // other than the message to show in the rest of the chain, otherwise
        // let miette render it as plain lines via `source()`.
        self.sole_child()
            .filter(|child| child.is_chain_rich())
            .map(|child| child as &dyn Diagnostic)
    }

    fn related<'a>(&'a self) -> Option<Box<dyn Iterator<Item = &'a dyn Diagnostic> + 'a>> {
        match self.children() {
            [] | [_] => None,
            children => {
                Some(Box::new(children.iter().map(|child| {
                    FrameDiagnostic::ref_cast(child) as &dyn Diagnostic
                })))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use binstalk::errors::{ErrorExt, ResultExt, crate_errors, message};
    use miette::{GraphicalReportHandler, GraphicalTheme};

    use super::*;

    fn render(err: Error) -> String {
        let mut out = String::new();
        GraphicalReportHandler::new_themed(GraphicalTheme::unicode_nocolor())
            .with_width(200)
            .render_report(&mut out, diagnostic(&err))
            .unwrap();
        out
    }

    #[test]
    fn exit_codes() {
        let failed = || Err::<(), _>(message!("failed"));
        let clone = || failed().or_raise_err(CloneFailed);

        for (res, code) in [
            (failed().or_raise_simple_msg("no exit"), 16),
            (failed().or_raise_err(Exit::Registry), 76),
            (clone().or_raise_err(Exit::Registry), 98),
            (clone(), 98),
            // The first crate that failed decides.
            (
                Err(crate_errors(vec![
                    Exit::UnspecifiedBinaries.with(message!("first")),
                    clone().or_raise_err(Exit::Registry).unwrap_err(),
                ])
                .unwrap()),
                86,
            ),
        ] {
            let err = res.unwrap_err();
            assert_eq!(exit_code(&err), ExitCode::from(code), "{err:?}");
        }
    }

    #[test]
    fn exit_merged_with_message() {
        let out = render(Exit::SubProcess.with(message!("subprocess cargo errored")));
        assert!(out.contains("binstall::subprocess"), "{out}");
        assert!(out.contains("subprocess cargo errored"), "{out}");
        assert!(!out.contains("subprocess failed"), "{out}");
    }

    #[test]
    fn help_and_plain_chain() {
        let err: Error = std::io::Error::other("os error")
            .raise()
            .raise(message!("Failed to open").with_help("Check the path"))
            .into();
        let out = render(Err::<(), _>(err).or_raise_err(Exit::Io).unwrap_err());
        assert!(out.contains("binstall::io"), "{out}");
        assert!(out.contains("help: Check the path"), "{out}");
        assert!(out.contains("os error"), "{out}");
    }

    #[test]
    fn leon_labels() {
        let err = leon::Template::parse("{ broken").unwrap_err();
        let out = render(
            Err::<(), _>(err)
                .or_raise_err(Exit::TemplateParse)
                .unwrap_err(),
        );
        assert!(out.contains("binstall::template"), "{out}");
        assert!(out.contains("{ broken"), "{out}");
    }
}
