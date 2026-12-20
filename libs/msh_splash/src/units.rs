use makepad_script::UnitTable;

/// Keep byte units local to the shell. The same table drives scanning,
/// static admission, and evaluation.
pub fn shell_units() -> UnitTable {
    UnitTable::standard()
        .with("KiB", 1024., 1.)
        .with("MiB", 1048576., 1.)
        .with("GiB", 1073741824., 1.)
        .with("TiB", 1099511627776., 1.)
        .with("kB", 1e3, 1.)
        .with("MB", 1e6, 1.)
        .with("GB", 1e9, 1.)
        .with("TB", 1e12, 1.)
}
