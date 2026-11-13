use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

/// Runs cleanup steps that must all run even when one of them panics.
///
/// Cleanup that runs when a call is dropped calls hooks and providers synchronously, and a panic
/// in one of them must not stop the rest, nor abort the process by escaping a `Drop` during an
/// unwind. Engines and the application share this rule.
#[doc(hidden)]
#[derive(Debug, Default)]
#[must_use = "a recorded panic is resumed by `finish`"]
pub struct CleanupPanics(Option<Box<dyn Any + Send>>);

impl CleanupPanics {
    /// Runs one step, keeping its panic for [`Self::finish`] if it is the first.
    pub fn run<R>(&mut self, step: impl FnOnce() -> R) -> Option<R> {
        match catch_unwind(AssertUnwindSafe(step)) {
            Ok(value) => Some(value),
            Err(panic) => {
                self.0.get_or_insert(panic);
                None
            }
        }
    }

    /// Resumes the first panic once every step has run.
    ///
    /// A thread that is already unwinding carries on with its own panic instead, since a second
    /// panic would abort the process.
    pub fn finish(self) {
        if let Some(panic) = self.0
            && !std::thread::panicking()
        {
            resume_unwind(panic);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_step_runs_and_the_first_panic_is_resumed() {
        let mut ran = Vec::new();
        let mut panics = CleanupPanics::default();
        for (step, message) in [
            (1, Some("audit log full")),
            (2, None),
            (3, Some("disk full")),
        ] {
            panics.run(|| {
                ran.push(step);
                if let Some(message) = message {
                    panic!("{message}");
                }
            });
        }

        let panic = catch_unwind(AssertUnwindSafe(|| panics.finish())).unwrap_err();
        assert_eq!(ran, [1, 2, 3]);
        assert_eq!(
            panic.downcast_ref::<String>().map(String::as_str),
            Some("audit log full")
        );
    }

    #[test]
    fn a_step_that_returns_gives_its_value() {
        let mut panics = CleanupPanics::default();
        assert_eq!(panics.run(|| 7), Some(7));
        panics.finish();
    }

    #[test]
    fn an_unwinding_thread_keeps_its_own_panic() {
        struct CleanUpWhileUnwinding;

        impl Drop for CleanUpWhileUnwinding {
            fn drop(&mut self) {
                let mut panics = CleanupPanics::default();
                panics.run(|| panic!("provider drop failed"));
                panics.finish();
            }
        }

        let panic = catch_unwind(|| {
            let _cleanup = CleanUpWhileUnwinding;
            panic!("guest trapped");
        })
        .unwrap_err();
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"guest trapped"));
    }
}
