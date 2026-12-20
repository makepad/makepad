//! Occlusion queries of one pass (`draw_ext_flags::HAS_OCCLUSION_QUERY`): the pass counts into a
//! query pool of its own, whose results go into the buffer its draws name once it ends.
use super::{device::{Device, error}, resources::Buffer, submit::Batch};
use makepad_vulkan::vk;
use std::sync::Arc;

const OCCLUSION: vk::QueryType = vk::QueryType::from_raw(0);
const PRECISE: vk::QueryControlFlags = vk::QueryControlFlags::from_raw(1);

type CopyQueryPoolResults = unsafe extern "system" fn(vk::CommandBuffer, vk::QueryPool, u32, u32, vk::Buffer, vk::DeviceSize, vk::DeviceSize, vk::QueryResultFlags);

/// A query pool, destroyed with the batch that counts into it.
pub(super) struct Pool { dev: Arc<Device>, raw: vk::QueryPool }
impl Drop for Pool { fn drop(&mut self) { unsafe { self.dev.raw.destroy_query_pool(self.raw, None); } } }

pub(super) struct Counting {
    pool: vk::QueryPool,
    copy: CopyQueryPoolResults,
    flags: vk::QueryControlFlags,
    set: Arc<Buffer>,
    /// The query of `set` each used slot of the pool counts for; the last one while `open`.
    queries: Vec<u32>,
    open: bool,
}

impl Counting {
    /// Counters for at most `draws` counting draws, whose results go into `set` (a u64 each).
    /// Recorded outside a render pass.
    pub fn new(dev: &Arc<Device>, set: Arc<Buffer>, draws: u32, batch: &mut Batch) -> Result<Self, String> {
        unsafe {
            let copy = dev.instance.table.get_device_proc_addr.and_then(|get| get(dev.raw.handle(), c"vkCmdCopyQueryPoolResults".as_ptr()))
                .ok_or("vkCmdCopyQueryPoolResults is unavailable")?;
            // SAFETY: the entry point of that name has this signature
            let copy = std::mem::transmute::<unsafe extern "system" fn(), CopyQueryPoolResults>(copy);
            let pool = dev.raw.create_query_pool(&vk::QueryPoolCreateInfo::default().query_type(OCCLUSION).query_count(draws), None).map_err(error)?;
            batch.query_pools.push(Pool { dev: dev.clone(), raw: pool });
            dev.raw.cmd_reset_query_pool(batch.cb, pool, 0, draws);
            let flags = if dev.features.occlusion_query_precise == vk::TRUE { PRECISE } else { vk::QueryControlFlags::empty() };
            batch.buffers.push(set.clone());
            Ok(Self { pool, copy, flags, set, queries: Vec::new(), open: false })
        }
    }

    /// The next draw counts into `query` (None: into none). False: the set has no such query.
    pub fn count(&mut self, dev: &Device, cb: vk::CommandBuffer, query: Option<u32>) -> bool {
        if self.open && query == self.queries.last().copied() { return true; }
        self.stop(dev, cb);
        let Some(query) = query else { return true; };
        if (u64::from(query) + 1) * 8 > self.set.size { return false; }
        unsafe { dev.raw.cmd_begin_query(cb, self.pool, self.queries.len() as u32, self.flags); }
        self.queries.push(query);
        self.open = true;
        true
    }

    /// Ends the open query, before the render pass ends.
    pub fn stop(&mut self, dev: &Device, cb: vk::CommandBuffer) {
        if !std::mem::take(&mut self.open) { return; }
        unsafe { dev.raw.cmd_end_query(cb, self.pool, self.queries.len() as u32 - 1); }
    }

    /// Writes the counts into the set, after the render pass.
    pub fn store(self, batch: &Batch) {
        if self.queries.is_empty() { return; }
        super::compute::barrier(batch);
        let mut first = 0;
        for run in self.queries.chunk_by(|a, b| a.checked_add(1) == Some(*b)) {
            unsafe {
                (self.copy)(batch.cb, self.pool, first, run.len() as u32, self.set.buffer, u64::from(run[0]) * 8, 8,
                    vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WAIT);
            }
            first += run.len() as u32;
        }
        super::compute::barrier(batch);
    }
}
