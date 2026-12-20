// SPDX-License-Identifier: MIT OR Apache-2.0
use crate::{device::{firmware, global}, AgxBackend, AgxComputeDevice, Dispatch, Pacing};
use apple_agx::ring::WorkClass;
use makepad_ai_accel::{AccelError, AccelResult, CancelToken, ComputeCommand, FenceHandle,
    FenceState, SubmissionGuard, SubmitOutcome, UnsupportedReason, WorkloadClass};
use makepad_os_gpu_exec::qos::GpuClass;
use std::collections::HashMap;

#[derive(Clone, Copy)]
struct Route {
    gpu: GpuClass,
    work: WorkClass,
    ceiling_ns: u64,
}

impl Route {
    fn new(class: WorkloadClass) -> AccelResult<Self> {
        match class {
            WorkloadClass::BackgroundAi => Ok(Self {
                gpu: GpuClass::BackgroundAi, work: WorkClass::Background, ceiling_ns: 750_000,
            }),
            WorkloadClass::InteractiveAi => Ok(Self {
                gpu: GpuClass::InteractiveAi, work: WorkClass::InteractiveAi, ceiling_ns: 1_500_000,
            }),
            // RealtimeAi would use the compositor's CL_2.
            WorkloadClass::RealtimeAi => Err(AccelError::Unsupported(UnsupportedReason::Backend)),
        }
    }
}

struct Batch<D: AgxComputeDevice> {
    route: Route,
    launches: Vec<Dispatch<D>>,
    next: usize,
    submitted: bool,
    cancel: CancelToken,
}

pub(crate) struct Pending<D: AgxComputeDevice> {
    pub fence: FenceHandle,
    batch: Batch<D>,
}

impl<D: AgxComputeDevice> Batch<D> {
    /// One fresh admission per physical kick. Only build HAL references for
    /// the affordable prefix, so renewing many short slices stays linear.
    fn kick(&mut self, device: &mut D, pacing: &Pacing, diagnostic: &mut Option<String>) -> AccelResult<()> {
        self.cancel.check()?;
        let Route { gpu, work, ceiling_ns } = self.route;
        let (now, slack_ns) = (pacing.sample)();
        let recommended_ns = pacing.qos.recommended_slice_ns(gpu, now).min(ceiling_ns);
        let mut left = recommended_ns.min(slack_ns);
        let rest = &self.launches[self.next..];
        let count = rest.iter().take_while(|d| {
            let Some(remaining) = left.checked_sub(d.estimated_ns) else { return false };
            left = remaining;
            true
        }).count();
        if count == 0 || !pacing.qos.try_begin(gpu, now) { return Err(AccelError::WouldBlock) }
        let result = self.cancel.check().and_then(|_| {
            device.submit_compute_slice(work, &rest[..count], recommended_ns, slack_ns).map_err(|e| {
                *diagnostic = Some(format!("CL_3 submission: {e:?}"));
                firmware(e)
            })
        });
        match result {
            Ok(n) if n != 0 => {
                self.next += n;
                self.submitted = true;
                Ok(())
            }
            other => {
                pacing.qos.end(gpu);
                other.and(Err(AccelError::WouldBlock))
            }
        }
    }

    fn advance(&mut self, device: &mut D, pacing: &Pacing, diagnostic: &mut Option<String>)
        -> AccelResult<FenceState> {
        if self.submitted {
            match device.compute_retired(self.route.work) {
                Ok(false) => return Ok(FenceState::Pending),
                Ok(true) => {
                    self.submitted = false;
                    pacing.qos.end(self.route.gpu);
                }
                Err(e) => {
                    // Neither a timeout nor a lost doorbell proves quiescence.
                    *diagnostic = Some(format!("CL_3 retirement: {e:?}"));
                    return Err(firmware(e))
                }
            }
        }
        if self.cancel.check().is_err() { return Ok(FenceState::Cancelled) }
        if self.next == self.launches.len() { return Ok(FenceState::Completed) }
        Ok(match self.kick(device, pacing, diagnostic) {
            Ok(()) | Err(AccelError::WouldBlock) => FenceState::Pending,
            Err(AccelError::Cancelled) => FenceState::Cancelled,
            Err(e) => FenceState::Failed(e),
        })
    }
}

impl<D: AgxComputeDevice> AgxBackend<'_, D> {
    fn prepare(&mut self, commands: &[ComputeCommand], class: WorkloadClass, cancel: CancelToken)
        -> AccelResult<Batch<D>> {
        let route = Route::new(class)?;
        let mut launches = Vec::new();
        let mut barrier = false;
        let mut access = HashMap::new();
        for cmd in commands {
            cancel.check()?;
            let ComputeCommand::Dispatch { kernel, launch, args } = cmd else {
                if !matches!(cmd, ComputeCommand::Barrier) { return Err(AccelError::InvalidResource) }
                barrier = true;
                continue
            };
            let estimated_ns = (self.state.pacing.estimate)(kernel, *launch);
            if estimated_ns == 0 || estimated_ns > route.ceiling_ns {
                return Err(AccelError::Unsupported(UnsupportedReason::Launch))
            }
            let program = self.state.kernels.get(kernel)?;
            let mut bindings = program.bind(*launch, args)?;
            barrier |= bindings.buffers.iter().any(|(b, write)| {
                access.get(&b.slot()).is_some_and(|prior: &bool| *prior || *write)
            });
            if barrier { access.clear() }
            let mut buffers = Vec::with_capacity(bindings.buffers.len() + 1);
            for (handle, write) in bindings.buffers {
                *access.entry(handle.slot()).or_default() |= write;
                buffers.push(self.state.pool.idle_backing(handle)?.clone());
            }
            if !bindings.params.is_empty() {
                program.addresses(&mut bindings.params, buffers.iter().map(D::agx_va));
                let pages = self.device.alloc_unified_pages(bindings.params.len() as u64).map_err(|e| {
                    self.state.diagnostic = Some(e);
                    AccelError::InvalidResource
                })?;
                let io = &mut self.io;
                self.device.with_unified_pages(&pages, |map| {
                    map.transfer(0, bindings.params.len(), |pa, range| io.write(pa, &bindings.params[range]))
                }).map_err(firmware)??;
                buffers.push(pages);
            }
            launches.push(Dispatch { kernel: program.native.clone(), buffers,
                global: global(*launch)?, local: launch.block, depends_on_prior: barrier, estimated_ns });
            barrier = false;
        }
        Ok(Batch { route, launches, next: 0, submitted: false, cancel })
    }

    pub(crate) fn submit(&mut self, commands: &[ComputeCommand], class: WorkloadClass, cancel: CancelToken)
        -> SubmitOutcome<FenceHandle> {
        if cancel.check().is_err() { return SubmitOutcome::Cancelled }
        if self.state.pending.is_some() || self.state.capturing { return SubmitOutcome::WouldBlock }
        let mut batch = match self.prepare(commands, class, cancel) {
            Ok(batch) => batch,
            Err(e) => return e.into(),
        };
        // One exclusive stream. HAL page leases, including private parameter
        // roots, live in the batch. No persistent CPU mappings to invalidate.
        let state = &mut self.state;
        let token = batch.cancel.clone();
        let result = state.pool.submit(SubmissionGuard::new([], ()), &token, |_, _| Ok(()), |_| {
            if batch.launches.is_empty() { return Ok(()) }
            batch.kick(self.device, &state.pacing, &mut state.diagnostic)
        });
        if let SubmitOutcome::Accepted(fence) = result {
            state.pending = Some(Pending { fence, batch });
        }
        result
    }

    /// Drive from the resident worker on completion or a fresh pacing sample.
    /// A yielded suffix remains part of its original fence.
    pub fn progress(&mut self) -> AccelResult<FenceState> {
        let state = &mut self.state;
        let Some(pending) = &mut state.pending else { return Ok(FenceState::Completed) };
        let status = pending.batch.advance(self.device, &state.pacing, &mut state.diagnostic)?;
        if status != FenceState::Pending {
            state.pool.retire(pending.fence, status, |_, _| Ok(()))?;
            state.pending = None;
            state.reclaim();
        }
        Ok(status)
    }
}
