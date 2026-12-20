---
doc_id: apple.installer-data
platform: apple
last_verified: 2026-12-20
revision: 1
confidence: VERIFIED-HW
upstream_baseline: "Apple File System Reference and MakepadOS Apple installer"
applies_to: "Apple Silicon Mac with MakepadOS installer Data volume"
---

# The installer Data volume

The dedicated installer creates an APFS container immediately before
MakepadOS-Store. It groups a System volume named MakepadOS with a Data
volume named MakepadOS-Data. Preboot and Recovery have separate roles.
The Data volume is a cache for the installer, including its private
`etc/bt/paired.bin` and optional six-byte `etc/bt/bd_addr`. The usual
runtime filesystem is the separate MakepadOS-Store partition.

## Read-only discovery

The format source is Apple's [Apple File System Reference](https://developer.apple.com/support/downloads/Apple-File-System-Reference.pdf),
sections on containers, object maps, volumes, file system objects and B-trees.
The layout constraints come from the dedicated installer in this tree.

* Use only the contiguous APFS predecessor of a verified store, within the
  installer size limit. Neither the APFS partition nor any object inside
  it grants a write window.
* A container block is 4096 bytes here. Validate the Fletcher-64 checksum
  of metadata after the first eight bytes. The NX block at zero locates the
  checkpoint descriptors. Select the newest consistent transaction in the
  descriptor ring. Do not recover deleted files from stale checkpoints.
* The container object map translates virtual volume objects. Require one
  matching System/Data pair with the same nonzero volume group. Use the
  Data volume's own map for filesystem nodes. Object-map lookup orders by
  object ID and transaction, selecting the newest version no later than
  the checkpoint. Reject deleted, encrypted or headerless mappings.
* A B-tree node has a 56-byte header. Keys grow from the end of the
  table of contents. Values use backward offsets from the end of the
  node, before the 40-byte tree information on root nodes. The object
  map has fixed-size entries. File records have variable sizes.
* Start with directory ID 2. Compare exact component bytes including the
  terminator in directory records. Only regular, single-block installer
  files are needed. Their stream length comes from inode extended field
  8. The first file extent is indexed by the inode's private ID and
  logical offset zero. Verify size and partition bounds before reading.
* Unsupported features or failed checks leave the running store alone.
  No decryption, keychain access, general path service or APFS writes
  are involved.

## Open Unknowns & Active RE Frontier

[UNKNOWN] Multi-extent or encrypted installer files are not read by the bare-metal discovery path; keep installer metadata as regular single-block files.

## Revision Log

- 2026-12-20 · r1 · Added hardware-library frontmatter and contract sections for the installer Data volume specification.
