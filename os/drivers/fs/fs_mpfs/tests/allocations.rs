//! A tree block is kept as the disk has it and read in place: nothing is made per record.
use fs_mpfs::{Block, Mpfs, MpfsBlockDevice, Result, BLOCK_SIZE, ROOT};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local!(static COUNT: Cell<usize> = const { Cell::new(0) });

struct Counting;

// SAFETY: every call goes to the system allocator unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        COUNT.set(COUNT.get() + 1);
        System.alloc(layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        COUNT.set(COUNT.get() + 1);
        System.realloc(ptr, layout, size)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

struct Disk {
    pages: Vec<Block>,
    reads: usize,
}

impl MpfsBlockDevice for Disk {
    fn block_count(&self) -> u64 { self.pages.len() as u64 }
    fn read_block(&mut self, block: u64, out: &mut Block) -> Result<()> {
        self.reads += 1;
        *out = self.pages[block as usize];
        Ok(())
    }
    fn write_block(&mut self, block: u64, data: &Block) -> Result<()> {
        self.pages[block as usize] = *data;
        Ok(())
    }
    fn flush(&mut self) -> Result<()> { Ok(()) }
}

fn allocations(f: impl FnOnce()) -> usize {
    let before = COUNT.get();
    f();
    COUNT.get() - before
}

#[test]
fn a_tree_block_is_one_allocation_and_a_lookup_in_it_none() {
    let disk = Disk { pages: vec![[0; BLOCK_SIZE]; 4096], reads: 0 };
    let mut fs = Mpfs::format(disk, [7; 16], "count").unwrap();
    let dir = fs.mkdir(ROOT, "dir", 0o755).unwrap();
    let names: Vec<String> = (0..400).map(|i| format!("{i:03}")).collect();
    for name in &names { fs.create_file(dir, name, 0o600).unwrap(); }
    fs.commit_txg().unwrap();
    let mut fs = Mpfs::mount(Disk { reads: 0, ..fs.into_device() }).unwrap();

    let mut find_all = || allocations(|| for name in &names { fs.lookup(dir, name).unwrap(); });
    let cold = find_all();
    assert_eq!(find_all(), 0);
    // The entries' own names and the list of them: nothing for the tree.
    let listed = allocations(|| assert_eq!(fs.readdir(dir, None, usize::MAX).unwrap().len(), names.len()));
    assert!(listed <= names.len() + 10, "{listed} allocations to list {} names", names.len());

    // An edit writes the blocks of its path and lists what goes into them, however many
    // records they hold.
    let ino = fs.lookup(dir, "200").unwrap().ino;
    fs.chmod(ino, 0o644).unwrap();
    let edited = allocations(|| (0..100).for_each(|mode| fs.chmod(ino, mode).unwrap()));
    assert!(edited <= 100 * 60, "{edited} allocations in 100 edits");

    // A mount reads the four superblocks, an edit the space indexes.
    let mut disk = fs.into_device();
    disk.reads = 0;
    let mut fs = Mpfs::mount(disk).unwrap();
    for name in &names { fs.lookup(dir, name).unwrap(); }
    let blocks = fs.into_device().reads - 4;
    // One each, and what the map of kept blocks grows by.
    assert!(cold <= blocks + blocks / 4 + 2, "{cold} allocations to load {blocks} blocks");
}
