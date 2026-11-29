# Wintun (Windows client only)

`wintun.dll` is the Wintun driver library by WireGuard LLC (https://www.wintun.net), version 0.14.1,
amd64, taken unchanged from `wintun-0.14.1.zip`
(SHA-256 of the zip: 07c256185d6ee3652e09fa55c0b673e2624b565e02c4b9091c79ca7d2f24ef51).
It creates the tunnel card `mlv0` on Windows. The Windows build of mlv-client carries it inside the
.exe (`include_bytes!` in `src/platform/windows.rs`) and writes it next to the .exe when it starts,
so the user only needs the one file. License: `LICENSE.txt` (redistribution of the unmodified,
signed DLL is allowed).
