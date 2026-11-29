// platform: everything in the client that depends on the operating system.
//
// The rest of the client (scheduler, encryption, pairing, the `up` command...) is the same on
// every system and calls only these functions. Each system has its own file with the same
// functions inside:
// - linux.rs:   the real code (sysfs, /proc/net/route, the `ip` command, SO_BINDTODEVICE)
// - windows.rs: the Windows client (M10): adapter list (GetAdaptersAddresses), IP_UNICAST_IF,
//               routes with `netsh`, wintun.dll carried inside the .exe, C:\ProgramData\mlv
//
// `#[cfg(target_os = "linux")]` compiles a line only when building for Linux, and
// `#[cfg(windows)]` only for Windows, so each build contains exactly one of the two files.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;
