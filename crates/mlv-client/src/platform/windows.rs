// windows.rs: the client's operating-system parts, for Windows (milestone M10). See mod.rs.
//
// The same functions as linux.rs, done the Windows way:
// - the network cards ("adapters") come from GetAdaptersAddresses, a Windows function that lists
//   every adapter with its name, number (index), state, addresses and gateways;
// - a link's socket is tied to its adapter with the IP_UNICAST_IF option (and bound to the
//   adapter's own address, so the messages also carry the right sender address);
// - the routes are added and removed with Windows' own `netsh` command;
// - the tunnel card is made by Wintun (wintun.dll), which is carried inside the .exe;
// - the settings folder C:\ProgramData\mlv is made readable for administrators only.
//
// Terms:
// - Adapter: Windows' word for a network card. Its "friendly name" is the one the user sees in
//   the Settings app ("Wi-Fi", "Ethernet 2"); that's the name used for links here.
// - unsafe: calling Windows' own functions directly means following rules the Rust compiler
//   can't check (valid pointers, big enough buffers). `unsafe { }` marks those few places.
// - Wide string: Windows writes text as 16-bit characters (UTF-16) ending with a 0.

use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::windows::io::AsRawSocket;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use socket2::Socket;
use tun_rs::DeviceBuilder;
use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
    GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
};
use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows_sys::Win32::Networking::WinSock::{
    AF_INET, IP_UNICAST_IF, IPPROTO_IP, SOCKADDR_IN, SOCKET, setsockopt,
};

/// The Wintun library, put inside the .exe when it is compiled (see wintun/README.md).
const WINTUN_DLL: &[u8] = include_bytes!("../../wintun/wintun.dll");

/// Where the client keeps its settings: C:\ProgramData\mlv (ProgramData is the folder for
/// settings shared by all users of the PC).
pub fn config_dir() -> PathBuf {
    let base = std::env::var_os("ProgramData").unwrap_or_else(|| "C:\\ProgramData".into());
    PathBuf::from(base).join("mlv")
}

/// Makes the settings folder readable and writable by administrators (and Windows itself)
/// only: it holds the PC's private key. `icacls` is Windows' tool for folder permissions:
/// /inheritance:r drops the permissions copied from ProgramData, /grant:r gives full access (F)
/// to the folder and everything created inside it later ((OI)(CI)). The groups are written as
/// their fixed numbers ("SIDs") so it works in every language of Windows:
/// S-1-5-32-544 = Administrators, S-1-5-18 = SYSTEM.
pub fn restrict_dir(dir: &Path) -> io::Result<()> {
    let status = Command::new("icacls")
        .arg(dir)
        .args([
            "/inheritance:r",
            "/grant:r",
            "*S-1-5-32-544:(OI)(CI)F",
            "/grant:r",
            "*S-1-5-18:(OI)(CI)F",
        ])
        .stdout(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(
            "could not protect the settings folder (icacls failed)",
        ))
    }
}

/// Stops with a clear message if the program was not started as administrator (creating the
/// tunnel card and changing routes need it). `net session` only works for administrators, so
/// whether it succeeds is a simple test.
pub fn check_admin() -> io::Result<()> {
    let ok = Command::new("net")
        .arg("session")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if ok {
        Ok(())
    } else {
        Err(io::Error::other(
            "run this as administrator (right-click the terminal -> Run as administrator)",
        ))
    }
}

/// Windows needs wintun.dll to create the tunnel card. We write our copy next to the .exe
/// (again only if it's missing or different) and tell tun-rs where it is.
pub fn tun_builder(builder: DeviceBuilder) -> io::Result<DeviceBuilder> {
    let exe = std::env::current_exe()?;
    let dll = exe.with_file_name("wintun.dll");
    let same = std::fs::read(&dll).is_ok_and(|bytes| bytes == WINTUN_DLL);
    if !same {
        std::fs::write(&dll, WINTUN_DLL)?;
    }
    // tun-rs's .mtu() also sets the card's IPv6 MTU on Windows, but IPv6 never allows less
    // than 1280 bytes, so Windows refused our 1216 ("The parameter is incorrect", error 87).
    // The tunnel carries no IPv6, so give IPv6 its minimum; IPv4 keeps TUN_MTU.
    Ok(builder
        .mtu_v6(1280)
        .wintun_file(dll.to_string_lossy().into_owned()))
}

/// What we need to know about one adapter.
struct Adapter {
    /// The name the user sees, e.g. "Wi-Fi".
    name: String,
    /// Windows' number for it (IPv4).
    index: u32,
    /// Connected and working right now.
    up: bool,
    /// Has a default gateway, i.e. it is a way to the Internet.
    has_gateway: bool,
    /// Its first IPv4 address, if it has one.
    address: Option<Ipv4Addr>,
}

/// Lists the adapters (IPv4 only) with GetAdaptersAddresses.
fn adapters() -> Vec<Adapter> {
    let flags = GAA_FLAG_INCLUDE_GATEWAYS
        | GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER;
    // The function fills a buffer we give it. If the buffer is too small, it says so and
    // tells us the size it needs; then we try again with that size.
    let mut size: u32 = 16 * 1024;
    for _ in 0..3 {
        // A buffer of u64s rather than bytes: the list inside must start on an 8-byte boundary.
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        let first = buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // SAFETY: `first` points to `size` writable bytes, as the function requires.
        let result = unsafe {
            GetAdaptersAddresses(AF_INET.into(), flags, std::ptr::null(), first, &mut size)
        };
        if result == ERROR_BUFFER_OVERFLOW {
            continue;
        }
        if result != NO_ERROR {
            return Vec::new();
        }
        // The answer is a chain: each adapter points to the next one (`Next`), the last to null.
        let mut list = Vec::new();
        let mut entry = first.cast_const();
        while !entry.is_null() {
            // SAFETY: the function filled the buffer with a valid chain; `buf` is still alive.
            let a = unsafe { &*entry };
            list.push(Adapter {
                name: unsafe { wide_to_string(a.FriendlyName) },
                index: unsafe { a.Anonymous1.Anonymous.IfIndex },
                up: a.OperStatus == IfOperStatusUp,
                has_gateway: !a.FirstGatewayAddress.is_null(),
                address: unsafe { first_ipv4(a) },
            });
            entry = a.Next;
        }
        return list;
    }
    Vec::new()
}

/// Reads a wide string (16-bit characters ending with 0) into a Rust String.
///
/// SAFETY: `text` must be null or point to such a string.
unsafe fn wide_to_string(text: *const u16) -> String {
    if text.is_null() {
        return String::new();
    }
    let mut len = 0;
    // SAFETY: we stop at the ending 0, which the caller promises is there.
    unsafe {
        while *text.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(text, len))
    }
}

/// The adapter's first IPv4 address.
///
/// SAFETY: `a` must come from GetAdaptersAddresses (its address chain is valid).
unsafe fn first_ipv4(a: &IP_ADAPTER_ADDRESSES_LH) -> Option<Ipv4Addr> {
    let mut unicast = a.FirstUnicastAddress;
    while !unicast.is_null() {
        // SAFETY: valid chain from GetAdaptersAddresses.
        let u = unsafe { &*unicast };
        let sockaddr = u.Address.lpSockaddr;
        if !sockaddr.is_null() && unsafe { (*sockaddr).sa_family } == AF_INET {
            // An IPv4 address: the general "socket address" is really a SOCKADDR_IN.
            let v4 = unsafe { &*sockaddr.cast::<SOCKADDR_IN>() };
            // S_addr is in network byte order (most significant byte first in memory).
            let raw = unsafe { v4.sin_addr.S_un.S_addr };
            return Some(Ipv4Addr::from(raw.to_ne_bytes()));
        }
        unicast = u.Next;
    }
    None
}

fn find(card: &str) -> Option<Adapter> {
    adapters().into_iter().find(|a| a.name == card)
}

/// Ties a socket to one adapter, so its messages always leave through it, even after the
/// tunnel's routes send everything else into the tunnel. Two steps:
/// - IP_UNICAST_IF: "send through adapter number N" (the number in network byte order);
/// - the returned address: the caller binds the socket to the adapter's own IPv4 address, so
///   the messages carry that adapter's sender address.
pub fn bind_to_card(socket: &Socket, card: &str) -> io::Result<SocketAddr> {
    let adapter =
        find(card).ok_or_else(|| io::Error::other(format!("no network adapter named '{card}'")))?;
    let address = adapter
        .address
        .ok_or_else(|| io::Error::other(format!("adapter '{card}' has no IPv4 address")))?;
    let value: u32 = adapter.index.to_be();
    // SAFETY: a valid socket, and a pointer to 4 readable bytes with their length.
    let result = unsafe {
        setsockopt(
            socket.as_raw_socket() as SOCKET,
            IPPROTO_IP,
            IP_UNICAST_IF,
            (&value as *const u32).cast(),
            4,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(SocketAddr::from((address, 0)))
}

/// Windows' number for adapter `card`, or None if there is none with that name right now. A
/// phone unplugged and plugged back in comes back with a new number (see `link_keeper`).
pub fn card_index(card: &str) -> Option<u32> {
    find(card).map(|a| a.index)
}

/// The adapters that are connected and have a default gateway: each is a way to the Internet,
/// so each becomes a link (e.g. "Wi-Fi" and a phone shared over USB). The tunnel `skip` is left
/// out.
pub fn default_route_cards(skip: &str) -> Vec<String> {
    adapters()
        .into_iter()
        .filter(|a| a.up && a.has_gateway && a.address.is_some() && a.name != skip)
        .map(|a| a.name)
        .collect()
}

/// True once adapter `card` is connected and working.
pub fn card_is_up(card: &str) -> bool {
    find(card).is_some_and(|a| a.up)
}

/// The two routes that send all the PC's traffic into the tunnel: 0.0.0.0/1 and 128.0.0.0/1
/// together cover every address, and each is more precise than the normal default route
/// (0.0.0.0/0), so they win without touching it (the links still reach the server through
/// their own adapters).
const HALVES: [&str; 2] = ["0.0.0.0/1", "128.0.0.0/1"];

/// Adds the tunnel routes. store=active: only until the next restart of Windows, so a crash
/// never leaves the PC without Internet for good.
///
/// The card is named by its number, not its name: after a client was killed without cleaning
/// up, Windows can briefly have a leftover card also called "mlv0", and routes added by name
/// went to that one and vanished with it. Afterwards we check that both routes are really
/// there, and try again a few times if not.
pub fn add_tunnel_route(tun: &str) -> io::Result<()> {
    for _ in 0..5 {
        let index = card_index(tun)
            .ok_or_else(|| io::Error::other(format!("no network adapter named '{tun}'")))?;
        for prefix in HALVES {
            let interface = format!("interface={index}");
            let prefix_arg = format!("prefix={prefix}");
            // "already exists" is fine: the route is there.
            let _ = run_netsh(&[
                "interface",
                "ipv4",
                "add",
                "route",
                &prefix_arg,
                &interface,
                "metric=1",
                "store=active",
            ]);
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
        if HALVES.iter().all(|prefix| route_exists(prefix, index)) {
            return Ok(());
        }
    }
    Err(io::Error::other(
        "could not add the tunnel routes (netsh interface ipv4 add route)",
    ))
}

/// True if the route `prefix` through adapter number `index` is in Windows' route table.
/// `netsh interface ipv4 show route` prints one route per line, with the prefix and the
/// adapter's number among the columns.
fn route_exists(prefix: &str, index: u32) -> bool {
    let Ok(out) = Command::new("netsh")
        .args(["interface", "ipv4", "show", "route"])
        .output()
    else {
        return false;
    };
    let index = index.to_string();
    String::from_utf8_lossy(&out.stdout).lines().any(|line| {
        let words: Vec<&str> = line.split_whitespace().collect();
        words.contains(&prefix) && words.contains(&index.as_str())
    })
}

/// Removes the tunnel routes (they also go away by themselves with the tunnel card).
pub fn remove_tunnel_route(tun: &str) {
    let interface = match card_index(tun) {
        Some(index) => format!("interface={index}"),
        None => format!("interface={tun}"),
    };
    for prefix in HALVES {
        let prefix_arg = format!("prefix={prefix}");
        let _ = run_netsh(&[
            "interface",
            "ipv4",
            "delete",
            "route",
            &prefix_arg,
            &interface,
        ]);
    }
}

/// Runs Windows' `netsh` network tool with these arguments.
fn run_netsh(args: &[&str]) -> io::Result<()> {
    let status = Command::new("netsh")
        .args(args)
        .stdout(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "'netsh {}' failed",
            args.join(" ")
        )))
    }
}
