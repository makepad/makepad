//! Linux thread-directed signal arguments on the single-process image.

#![forbid(unsafe_code)]

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Error { Invalid, OtherProcess }

pub(super) fn target(pid: usize, tid: usize, signal: usize) -> Result<(u64, i32), Error> {
    // Reject out-of-range words before narrowing so no other thread can alias a tid.
    let positive = 1..=i32::MAX as usize;
    if !positive.contains(&pid) || !positive.contains(&tid) || signal > i32::MAX as usize {
        return Err(Error::Invalid);
    }
    if pid != crate::syscall::PID as usize { return Err(Error::OtherProcess) }
    // pthread_kill checks the live thread table and the signal range, including
    // signal 0 (existence probe). pthread_self and gettid both use JIT_TCB_TID.
    Ok((tid as u64, signal as i32))
}

#[cfg(all(test, feature = "self-tests"))]
mod tests {
    use super::*;

    #[test]
    fn tgkill_targets_only_this_image_and_never_truncates() {
        let pid = crate::syscall::PID as usize;
        assert_eq!(target(pid, 7, 0), Ok((7, 0)));
        assert_eq!(target(pid, 7, 40), Ok((7, 40)));
        assert_eq!(target(pid + 1, 7, 40), Err(Error::OtherProcess));
        for args in [(0, 7, 40), (pid, 0, 40), (pid, usize::MAX, 40), (pid, 7, usize::MAX)] {
            assert_eq!(target(args.0, args.1, args.2), Err(Error::Invalid));
        }
        #[cfg(target_pointer_width = "64")]
        assert_eq!(target(pid, (1 << 32) + 7, 40), Err(Error::Invalid));
    }
}
