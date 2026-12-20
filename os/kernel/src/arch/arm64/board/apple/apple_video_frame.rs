//! Ordering of the SCALER0 producer and the AVE command that reads its output.

/// Always wait after a successful kick, including on preparation failure. A
/// scaler failure discards any unpublished command and takes precedence over
/// the recoverable preparation result.
pub(super) fn prepare_during_scale<T, P, S>(
    kick: impl FnOnce() -> Result<(), S>,
    prepare: impl FnOnce() -> Result<T, P>,
    wait: impl FnOnce() -> Result<(), S>,
) -> Result<Result<T, P>, S> {
    kick()?;
    let command = prepare();
    wait()?;
    Ok(command)
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::{Cell, RefCell};

    #[test]
    fn publishes_only_after_scaling_and_preparation_succeed() {
        let steps = RefCell::new(Vec::new());
        let encode = |kick, prepare, wait| {
            steps.borrow_mut().clear();
            prepare_during_scale(
                || { steps.borrow_mut().push("kick"); kick },
                || { steps.borrow_mut().push("prepare"); prepare },
                || { steps.borrow_mut().push("wait"); wait },
            )??;
            steps.borrow_mut().push("submit");
            Ok(())
        };
        assert_eq!(encode(Err("start"), Ok(()), Ok(())), Err("start"));
        assert_eq!(*steps.borrow(), ["kick"]);
        assert_eq!(encode(Ok(()), Err("invalid"), Ok(())), Err("invalid"));
        assert_eq!(*steps.borrow(), ["kick", "prepare", "wait"]);
        assert_eq!(encode(Ok(()), Err("invalid"), Err("timeout")), Err("timeout"));
        assert_eq!(*steps.borrow(), ["kick", "prepare", "wait"]);
        assert_eq!(encode(Ok(()), Ok(()), Ok(())), Ok(()));
        assert_eq!(*steps.borrow(), ["kick", "prepare", "wait", "submit"]);
    }

    #[test]
    fn scaler_failure_drops_the_unpublished_command() {
        struct Command<'a>(&'a Cell<bool>);
        impl Drop for Command<'_> {
            fn drop(&mut self) { self.0.set(true); }
        }
        let dropped = Cell::new(false);
        let result = prepare_during_scale(
            || Ok(()),
            || Ok::<_, ()>(Command(&dropped)),
            || {
                assert!(!dropped.get());
                Err("timeout")
            },
        );
        assert!(matches!(result, Err("timeout")));
        assert!(dropped.get());
    }
}
