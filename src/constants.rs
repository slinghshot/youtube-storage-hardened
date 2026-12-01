pub const WIDTH: usize = 1280;
pub const HEIGHT: usize = 720;
pub const BLOCK: usize = 4;
pub const FRAME_BYTES: usize = WIDTH * HEIGHT / (BLOCK * BLOCK * 8);
pub const LEGACY_MAX_PAYLOAD: usize = 64 << 20;
pub const LEGACY_MAX_EXPANDED: u64 = 256 << 20;
/// Files and folders allowed in a new backup, and by default in an authenticated restore.
pub const MAX_ENTRIES: usize = 250_000;
/// Default entry limit for unauthenticated version 0.2 archives.
pub const LEGACY_MAX_ENTRIES: usize = 4096;
