/// Confirmation payload for the stock-firmware reboot command.
pub const REBOOT_STOCK_PAYLOAD: &[u8] = b"REVERT_STOCK_RIGOL\0";

/// What the safe-mode responder hands the patch service with each source patch, ahead of the
/// payload bytes: who to answer, and with which sequence number.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OtaPatchMeta {
    pub seq: u32,
    pub peer_ip: [u8; 4],
    pub peer_mac: [u8; 6],
    pub peer_port: u16,
}

impl OtaPatchMeta {
    pub const LEN: usize = 16;

    pub fn to_bytes(&self) -> [u8; Self::LEN] {
        let mut b = [0u8; Self::LEN];
        b[0..4].copy_from_slice(&self.seq.to_le_bytes());
        b[4..8].copy_from_slice(&self.peer_ip);
        b[8..14].copy_from_slice(&self.peer_mac);
        b[14..16].copy_from_slice(&self.peer_port.to_le_bytes());
        b
    }

    pub fn from_bytes(b: &[u8; Self::LEN]) -> Self {
        Self {
            seq: u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            peer_ip: [b[4], b[5], b[6], b[7]],
            peer_mac: [b[8], b[9], b[10], b[11], b[12], b[13]],
            peer_port: u16::from_le_bytes([b[14], b[15]]),
        }
    }
}

/// Limits for both the volatile and persistent USB-C store transfers.
pub const APPLE_STORE_UPLOAD_MAX: usize = 256 << 20;
pub const APPLE_STORE_UNPACKED_MAX: usize = 1 << 30;

/// Apple Stage-2 Ping capability: booting a RAM store needs a cold GPU.
pub const APPLE_COLD_RESCUE: u32 = 1 << 7;
/// Stage-2 observed EL2 with translation on and HCR_EL2.E2H + TGE.
/// Distinct from the separate Apple-HV tracer (bit 6).
pub const APPLE_STAGE2_VHE: u32 = 1 << 8;
/// Passive CDC announcement lets a host wait for Stage-2 without cancelling Stage-1 auto-boot.
pub const APPLE_STAGE2_READY: &[u8] = b"MAKEPAD1 Stage-2 rescue ready\n";

#[cfg(any(test, feature = "alloc"))]
pub mod lz4_frame;

/// Dedicated authenticated datagrams on the maintenance port. A v1 MKPO
/// request or MKPA reply can never be interpreted as a pool operation.
pub const OTA_POOL_MAGIC: [u8; 4] = *b"MKP2";
pub const OTA_POOL_VERSION: u8 = 2;
pub const OTA_POOL_STREAM: u8 = 1;
pub const OTA_POOL_MERGE: u8 = 2;
pub const OTA_POOL_RESET: u8 = 4;
pub const OTA_POOL_CAPS: u8 = OTA_POOL_STREAM | OTA_POOL_MERGE | OTA_POOL_RESET;

impl<L: crate::StoreHoldList> crate::StoreHolds<L> {
    /// Every named pool protects a subtree of /cache/ until reboot, even
    /// between leases. Check before the first batch of a legacy clear.
    pub fn ota_can_clear_cache(&self) -> bool {
        self.list.records().is_empty()
    }

    /// The maintenance writer holds STORE for the entire COW transaction.
    /// No collector, lease or staging claim may span this operation.
    pub fn ota_pool_idle(&self, selector: &[u8]) -> bool {
        self.pool(selector).is_none_or(|pool| {
            !self.list.records().iter().any(|r| r.pool == pool.handle && r.kind != crate::STORE_HOLD_POOL)
        })
    }
}
