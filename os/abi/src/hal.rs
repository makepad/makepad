#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HalError {
    Unsupported,
    InvalidArg,
    OutOfMemory,
    AlreadyMapped,
    NotMapped,
    WxViolation, // WRITE | EXEC asked for at once
    UnalignedAddress,
    /// A device did not do what it was asked (a failed transfer, a short read).
    Io,
    /// Stored data failed its checksum or its structure.
    Corrupt,
    NotFound,
    /// The medium is full.
    NoSpace,
}
