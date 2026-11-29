# Rust notes: glossary for a C programmer

One row per concept, added when it first appears in the project. The milestone column says where it
showed up first.

## Language basics

| Rust term | C equivalent | One-line explanation | First seen |
|-----------|--------------|----------------------|------------|
| `use std::net::UdpSocket;` | `#include <sys/socket.h>` (roughly) | Brings a name into scope so you can write it without its full path; copies no code. | M1 |
| crate | a library (`.a`) or a program | A unit of compilation; `mlv-proto` is a library crate, client and server are binary crates. | M1 |
| `pub` | non-`static` function | Makes an item visible outside its module/crate; everything is private by default. | M1 |
| `let x = ...;` | `const T x = ...;` | Variables are immutable by default. | M1 |
| `let mut x = ...;` | `T x = ...;` | `mut` allows the variable to be changed. | M1 |
| `const NAME: T = ...;` | `#define` / `static const` | A compile-time constant; the type is mandatory. | M1 |
| `u8`, `u16`, `u32`, `u64` | `uint8_t` ... `uint64_t` | Fixed-size unsigned integers; no implicit conversions between them. | M1 |
| `[0u8; 1500]` | `uint8_t buf[1500] = {0};` | Fixed-size array with all elements initialised; always initialised, never garbage. | M1 |
| `()` (unit) | `void` | The "no value" type; `fn f() -> ()` returns nothing useful. | M1 |
| tuple `(a, b)` | a small anonymous struct | Groups values without naming a struct; `let (n, addr) = f();` unpacks it. | M1 |
| `loop { }` | `for (;;) { }` | Infinite loop; leave with `break`, `return` or `?`. | M1 |
| last expression without `;` | `return expr;` | The final expression of a block is its value, so a function's last line can be its result. | M1 |
| `match` | `switch` | Compares a value against patterns; must cover every case (`_` = default); no fall-through. | M1 |
| match guard `4 if len >= 20 =>` | `case 4: if (len >= 20)` | Extra condition on a `match` arm; if false, the next arm is tried. | M1 |
| `if let Err(e) = x { }` | `if (ret < 0) { ... }` | Runs the block only when `x` matches one pattern; a short `match`. | M1 |
| `//` / `///` | `/* */` / Doxygen `/** */` | Comment / doc comment that `cargo doc` turns into documentation. | M1 |

## Memory: ownership and borrowing

| Rust term | C equivalent | One-line explanation | First seen |
|-----------|--------------|----------------------|------------|
| ownership | "who calls `free()`" | Each value has exactly one owner; it is freed automatically when the owner goes out of scope. | M1 |
| `&T` (shared borrow) | `const T *` | Read-only reference; the compiler proves it never outlives the value. | M1 |
| `&mut T` (mutable borrow) | `T *` | Writable reference; only one may exist at a time, so no two pointers modify the same data. | M1 |
| slice `&[u8]`, `&buf[..n]` | `uint8_t *p, size_t len` | Pointer + length in one value; indexing is bounds-checked. | M1 |
| `&str` | `const char *` (not NUL-terminated) | Borrowed UTF-8 text: pointer + length. String literals are `&'static str`. | M1 |
| `String` | `malloc`'d `char *` | Owned, growable text on the heap; freed automatically. `.to_string()` makes one from `&str`. | M1 |
| `Arc<T>` | `malloc`'d pointer + atomic refcount | Shared ownership across threads; freed when the last `Arc` is dropped. `Arc::clone` only bumps the count. | M1 |

## Errors

| Rust term | C equivalent | One-line explanation | First seen |
|-----------|--------------|----------------------|------------|
| `Result<T, E>` (`Ok` / `Err`) | return `-1` and set `errno` | A return value that is either a success value or an error; it can't be ignored by accident. | M1 |
| `io::Result<T>` | same, for system calls | Shorthand for `Result<T, std::io::Error>`. | M1 |
| `?` operator | `if (ret < 0) return ret;` | If the value is `Err`, return it from the current function; otherwise unwrap the `Ok` value. | M1 |
| `Option<T>` (`Some` / `None`) | a pointer that may be `NULL` | A value that may be absent; you must check before using it. | M1 |
| `.expect("msg")` | `if (!p) { fprintf(stderr, msg); abort(); }` | Unwraps `Some`/`Ok`, or stops the program with the message ("panic"). | M1 |
| `process::exit(1)` | `exit(1)` | Ends the whole process immediately. | M1 |

## Functions, types and macros

| Rust term | C equivalent | One-line explanation | First seen |
|-----------|--------------|----------------------|------------|
| method `x.f()` | `f(&x)` | A function attached to a type; `x` is passed as the first argument automatically. | M1 |
| `Type::new()` | `type_create()` | Associated function (no `self`); `new` is the usual name for a constructor. | M1 |
| builder pattern | filling a config struct, then one call | Chained setter calls (`.name().mtu()`) followed by `.build()`. | M1 |
| macro `println!`, `format!` | `printf`, `snprintf` | The `!` marks a macro; format strings are checked at compile time; `{x}` inserts a variable. | M1 |
| `eprintln!` | `fprintf(stderr, ...)` | `println!` to stderr. | M1 |
| `env::args().nth(1)` | `argc > 1 ? argv[1] : NULL` | Iterator over command-line args; `nth(1)` returns an `Option<String>`. | M1 |

## Threads

| Rust term | C equivalent | One-line explanation | First seen |
|-----------|--------------|----------------------|------------|
| closure `\|\| { ... }` | function pointer + `void *arg` | An anonymous function that can use the variables around it. | M1 |
| `move` closure | copying args into a heap struct for the thread | The closure takes ownership of the variables it uses, so they live as long as it does. | M1 |
| `thread::spawn(f)` | `pthread_create(&t, NULL, f, arg)` | Starts an OS thread running the closure; the compiler checks that the data it shares is thread-safe. | M1 |

## Testing

| Rust term | C equivalent | One-line explanation | First seen |
|-----------|--------------|----------------------|------------|
| `#[test]` | a hand-written `test_*()` function | Marks a function as a unit test; `cargo test` finds and runs it. | M1 |
| `#[cfg(test)] mod tests` | `#ifdef TEST` | Code compiled only when running tests. | M1 |
| `assert_eq!(a, b)` | `assert(a == b)` | Fails the test and prints both values if they differ. | M1 |

## Async and tokio

| Rust term | C equivalent | One-line explanation | First seen |
|-----------|--------------|----------------------|------------|
| async (the idea) | an `epoll` event loop with callbacks | Many waits share a few threads: work pauses while waiting and resumes when its data arrives. | M3 |
| `async fn` | none | A function that can pause at each `.await`; calling it doesn't run it, it returns a future. | M3 |
| future | a saved state struct for a callback | A paused piece of work holding its local variables; it runs only when awaited or spawned. | M3 |
| `.await` | `epoll_wait` + resuming the right handler | "Pause here until the result is ready" (doesn't pause if it already is); never blocks the thread. | M3 |
| runtime (tokio) | the event loop + a thread pool | Keeps the list of tasks, asks Linux which sockets/cards have data (epoll), resumes the right task. | M3 |
| task | a lightweight thread | One independent piece of async work scheduled by tokio; far cheaper than an OS thread. | M3 |
| `#[tokio::main]` | `main` that starts the event loop | Starts the tokio runtime, then runs `async fn main` inside it. | M3 |
| `tokio::spawn(fut)` | `pthread_create` | Hands a future to tokio as a new task, which starts running; returns a `JoinHandle`. | M3 |
| `JoinHandle` | `pthread_t` for `pthread_join` | A ticket for a spawned task; awaiting it gives `Ok(result)`, or `Err` if the task panicked. | M3 |
| `'static` rule for tasks | not freeing what a thread still uses | A task may outlive its creator, so it must own its data (e.g. an `Arc` clone), not borrow it. | M3 |
| `tokio::select!` | `select()` / `poll()` on several fds | Waits on several futures at once and runs the branch of the first one that is ready. | M3 |
| blocking inside async (mistake) | a slow call inside an event-loop callback | A blocking call (std socket, `thread::sleep`) freezes the whole thread and every task on it. | M3 |
| `tokio::net::UdpSocket` | non-blocking UDP socket on epoll | UDP socket whose `send`/`recv` are awaited instead of blocking. | M3 |
| `io::Error::other(e)` | none | Wraps any other error type into an `io::Error`. | M3 |

## Language extras

| Rust term | C equivalent | One-line explanation | First seen |
|-----------|--------------|----------------------|------------|
| attribute `#[...]` | `__attribute__((...))`, `#pragma` | An instruction to the compiler about the item right below it. | M1 |
| panic | `abort()` with a message | The program (or task) hit an unrecoverable error, e.g. `.expect` on `None`, and stops. | M1 |

## Cargo

| Rust term | C equivalent | One-line explanation | First seen |
|-----------|--------------|----------------------|------------|
| `Cargo.toml` | Makefile + list of libraries | Describes a crate: its name, settings and dependencies. | M1 |
| workspace | a top-level Makefile building sub-projects | Several crates built together, sharing one `Cargo.lock` and one `target/` folder. | M1 |
| dependency | linking a library (`-lfoo`) | A library crate your crate uses; Cargo downloads and builds it for you. | M1 |
| feature | `#ifdef` build options of a library | Optional part of a library, switched on in `Cargo.toml` (e.g. tokio's `net`). | M3 |
| `[workspace.dependencies]` + `x.workspace = true` | one shared `config.mk` | Declare a library's version and features once; each crate opts in. | M3 |
| `Cargo.lock` | pinned library versions | Records the exact version of every library so every build uses the same ones; never edited by hand. | M3 |

## Types, traits and modules (M4)

| Rust term | C equivalent | One-line explanation | First seen |
|-----------|--------------|----------------------|------------|
| module, `mod x;` / `pub mod x;` | a `.c` file + its `.h` | Splits code into files; `pub` lets other crates use it (`mlv_proto::header::Header`). | M4 |
| `struct` | `struct` | A type made of named fields. | M4 |
| `impl Type { ... }` | functions taking `struct t *` | Groups the functions (methods) that belong to a type. | M4 |
| `self`, `&self`, `&mut self` | the `struct t *this` argument | The value a method is called on: owned, borrowed read-only, or borrowed writable. | M4 |
| `Self` | the struct's own name | Inside an `impl`, a short name for the type being implemented. | M4 |
| associated const `Probe::LEN` | `#define PROBE_LEN 16` | A constant that belongs to a type. | M4 |
| `enum` | `enum` | A type that is one of a fixed list of variants. | M4 |
| enum with data, e.g. `TooShort(usize)` | tagged `union` + tag `enum` | Each variant can carry its own values; `match` tells them apart safely. | M4 |
| `#[repr(u8)]` | `enum : uint8_t` | Stores each variant as the given number, so `x as u8` gives the wire value. | M4 |
| `#[derive(Debug, Clone, Copy, PartialEq, Eq)]` | hand-written print/copy/compare functions | Asks the compiler to write standard abilities: print with `{:?}`, copy, compare with `==`. | M4 |
| trait | an interface / table of function pointers | A set of methods a type promises to have (e.g. `Display`, `Default`). | M4 |
| `impl Trait for Type` | filling in the function table | Gives a type the methods a trait asks for. | M4 |
| `Display` / `std::error::Error` | a `to_string`-style function | `Display` decides how `{}` prints a value; `Error` marks it as an error type. | M4 |
| `Default` | an `init()` returning an empty value | The standard way to build "an empty one"; clippy wants it next to an argument-less `new()`. | M4 |
| `-> !` (never type) | `noreturn` | The function never returns (here: it always calls `process::exit`). | M4 |
| `type Slot = Option<Vec<u8>>;` | `typedef` | A new short name for an existing type. | M4 |

## Values and collections (M4)

| Rust term | C equivalent | One-line explanation | First seen |
|-----------|--------------|----------------------|------------|
| `Vec<T>` | `malloc`'d growable array | A list that can grow; owns its elements. | M4 |
| `BTreeMap<K, V>` | a sorted tree (e.g. red-black) | Key-value map kept sorted by key; `first_key_value()` gives the smallest. | M4 |
| `f64`, `as` casts | `double`, `(type)x` | 64-bit float; `as` converts between number types (may truncate). | M4 |
| `to_be_bytes()` / `from_be_bytes()` | `htonl()` / `ntohl()` + `memcpy` | Number to big-endian bytes and back. | M4 |
| `try_into()` | checked conversion | Converts a slice to a fixed-size array (or a big number to a smaller one); fails if it doesn't fit. | M4 |
| `Option` helpers: `ok_or`, `get_or_insert`, `is_none_or`, `copied`, `flatten`, `get(..)` | `if (p == NULL) ...` checks | Small functions for working with "maybe a value" without writing `match` each time. | M4 |
| `let Some(x) = ... else { return; };` | `if (!x) return;` | "let-else": unpack the value or leave right away. | M4 |
| `while let Some(x) = ...` | `while ((x = next()) != NULL)` | Loop as long as the pattern matches. | M4 |
| `.iter_mut().enumerate()` | `for (i = 0; i < n; i++) { T *p = &a[i]; }` | Walk a list with writable access and the position of each element. | M4 |
| `collect()` into `Result<Vec<_>, _>` | loop that stops at the first error | Gathers results into a list, or gives the first error instead. | M4 |
| `saturating_sub`, `saturating_duration_since` | `a > b ? a - b : 0` | Subtraction that stops at zero instead of wrapping around. | M4 |
| `Instant`, `Duration` | `clock_gettime(CLOCK_MONOTONIC)`, `struct timespec` | A moment on a clock that never goes backwards, and a length of time. | M4 |
| `split_once`, `parse`, `map_err` | `strchr`, `strtod`, converting error codes | Cut text at a character, read a number from text, change the error type. | M4 |
| `write!(string, ...)` | `snprintf` appending to a buffer | Adds formatted text to a `String`. | M4 |

## Sharing between tasks (M4)

| Rust term | C equivalent | One-line explanation | First seen |
|-----------|--------------|----------------------|------------|
| `Mutex<T>`, `.lock()` | `pthread_mutex_t` + the data it protects | The data is inside the lock: you can only reach it by locking. | M4 |
| lock guard | `pthread_mutex_unlock` at end of scope | `lock()` returns a guard; the lock is released when the guard goes away (end of statement or block). | M4 |
| don't hold a lock across `.await` | don't sleep while holding a mutex | Other tasks would be stuck; for a std `Mutex` the compiler refuses it inside spawned tasks. | M4 |
| `AtomicU64`, `fetch_add`, `Ordering::Relaxed` | `atomic_fetch_add` (C11 `<stdatomic.h>`) | A number several tasks can change at once without a lock; `fetch_add` returns the old value. | M4 |
| `mpsc::channel` (Sender / Receiver) | a thread-safe queue / pipe | Tasks put messages in one end and another task takes them out of the other. | M4 |
| `JoinSet` | an array of `pthread_t` | Holds many spawned tasks; `join_next()` waits for whichever finishes first. | M4 |
| `time::interval`, `time::sleep_until` | `timerfd` | Tick every N ms; sleep until a given moment (both awaited, not blocking). | M4 |

## Encryption and error handling (M5)

| Term | C equivalent | One-line explanation | First seen |
|------|--------------|----------------------|------------|
| `impl From<snow::Error> for HandshakeError` | a function converting one error code into another | Lets `?` turn a library's error into our own error type automatically. | M5 |
| `..h` (struct update syntax) | copy the struct, then change some fields | `Header { seq: 43, ..h }` = a copy of `h` with only `seq` changed. | M5 |
| `Option::filter(cond)` | `if (p && !cond(p)) p = NULL;` | Keeps `Some(x)` only if the condition is true for `x`, else gives `None`. | M5 |
| `is_some_and(cond)` | `p != NULL && cond(*p)` | True if there is a value and the condition holds for it. | M5 |
| `iter.peekable()`, `peek()` | look at the next `argv[i]` without `i++` | Look at the next item of an iterator without taking it. | M5 |
| `if let ... && cond` (let chain) | `if ((p = f()) && cond)` | Match a pattern and test a condition in one `if` (edition 2024). | M5 |
| `HashMap<K, V>` | a hash table | Key -> value table (here: client key -> time of its last handshake). | M5 |
| `OpenOptions::new().create_new(true).mode(0o600)` | `open(path, O_WRONLY \| O_CREAT \| O_EXCL, 0600)` | Create a file that must not exist yet, readable only by its owner. | M5 |
| `u8::from_str_radix(s, 16)` | `strtol(s, NULL, 16)` | Read a number written in base 16 (hexadecimal). | M5 |
| `format!("{b:02x}")` | `sprintf(buf, "%02x", b)` | Two-digit hexadecimal, with a leading zero if needed. | M5 |
| `time::timeout(d, work)` | `poll()` with a timeout | Waits for `work` at most `d`; gives `Err` if the time ran out. | M5 |
| `[profile.dev] opt-level` | `gcc -O1` | How much the compiler optimizes a build; `[profile.dev.package."*"]` sets it for libraries only. | M5 |

## M8: one-file setup

| Term | C equivalent | One-line explanation | First seen |
|------|--------------|----------------------|------------|
| `#[cfg(target_os = "linux")]` / `#[cfg(windows)]` / `#[cfg(unix)]` | `#ifdef __linux__` / `_WIN32` | Compiles an item only for that system; `platform/` uses it to pick linux.rs or windows.rs. | M8 |
| `mod platform;` + `pub use linux::*;` | one header, two .c files | One module name, one implementation file per system, same functions. | M8 |
| `cargo check --target x86_64-pc-windows-gnu` | cross-compiling with mingw | Type-checks the code for Windows without building or running it. | M8 |
| static binary (musl target) | `gcc -static` | One self-contained file that runs on any 64-bit Linux. | M8 |
| `default-features = false` (Cargo) | | Turns off a library's optional parts; here it dropped `ring`, a dependency partly in C. | M8 |
| base32 (Crockford) | | Writes bytes as letters/digits, 5 bits per character, without look-alike letters. | M8 |
| Fletcher-16 checksum | | Two running sums that catch a wrong or swapped character in the pairing code. | M8 |
| `tokio::signal::ctrl_c()`, `signal(SignalKind::terminate())` | `signal(SIGINT/SIGTERM, ...)` | Wait for Ctrl+C / a stop request, to clean up before exiting. | M8 |
| `std::process::Command` | `fork` + `execvp` | Runs another program (`ip`, `nft`, `systemctl`) and waits for it. | M8 |
| systemd service (unit file) | | Tells Linux to start a program at boot and restart it if it crashes. | M8 |
| `std::env::current_exe()` | `readlink("/proc/self/exe")` | The path of the running program (install copies itself from there). | M8 |

## M10: Windows client

| Term | C equivalent | One-line explanation | First seen |
|------|--------------|----------------------|------------|
| `unsafe { }` | (all of C) | Marks code whose memory rules the compiler can't check, e.g. calling a Windows function with raw pointers. | M10 |
| `windows-sys` | `#include <windows.h>` | Rust declarations of Windows' own functions and structs. | M10 |
| `include_bytes!` | `xxd -i` into a `uint8_t[]` | Puts a whole binary file (wintun.dll) inside the program at compile time. | M10 |
| raw pointer `*const T` / `.cast::<U>()` | `const T *` / `(U *)p` | A plain address, as in C; reading through it needs `unsafe`. | M10 |
| `[target.'cfg(windows)'.dependencies]` | | A Cargo dependency used only when building for Windows. | M10 |
| cross-compiling, MinGW | `x86_64-w64-mingw32-gcc` | Building a Windows .exe on Linux with a Windows-targeting linker. | M10 |
| wide string (UTF-16) | `wchar_t *` | Windows' text: 16-bit characters ending with 0. | M10 |
| Wintun | | WireGuard's small Windows driver that creates a TUN card. | M10 |
| IP_UNICAST_IF | | Windows socket option: send this socket's messages through adapter number N. | M10 |
| ACL, `icacls`, SID | | Windows file permissions; a SID is the fixed number of a user or group. | M10 |

## M9: client dashboard

| Term | C equivalent | One-line explanation | First seen |
|------|--------------|----------------------|------------|
| `AtomicU64::fetch_add(n, Ordering::Relaxed)` | `atomic_fetch_add_explicit(..., memory_order_relaxed)` | Adds to a shared counter without a lock; "Relaxed" = only the count matters, not its order with other memory. | M9 |
| `include_str!("dashboard.html")` | `xxd -i` into a `char[]` | Puts a file's text into the program when it is compiled, so the page ships inside the binary. | M9 |
| `tokio::net::TcpListener` | `socket` + `bind` + `listen` + `accept` | Waits for TCP connections (here: the browser asking for the page). | M9 |
| `BTreeMap<K, V>` | a sorted map / tree | A key -> value table kept in key order (settings saved in the same order every time). | M9 |
| `VecDeque<T>` | ring buffer | A list with cheap adding at one end and removing at the other (the 2-minute speed history). | M9 |
| `..Default::default()` | | "All the other fields as in the default value" when building a struct. | M9 |
| HTTP request / response | | Text lines: `GET /path HTTP/1.1`, headers `Name: value`, a blank line; the answer starts with `HTTP/1.1 200 OK`. | M9 |
| loopback (127.0.0.1, localhost) | | An address that never leaves the computer: only programs on this PC can reach the dashboard. | M9 |
| CSRF (cross-site request forgery) | | Another web site making your browser send a request to a local server; blocked by requiring a custom header (`X-MLV`) and checking `Host`. | M9 |
| JSON | | Text format for data (`{"name": value, "list": [1, 2]}`) that JavaScript reads directly. | M9 |
| `fetch()` (JavaScript) | | The page's way to ask the client for `/api/state` or send `/api/set` without reloading. | M9 |

## M7: spec gaps

| Term | C equivalent | One-line explanation | First seen |
|------|--------------|----------------------|------------|
| `tokio::sync::watch` channel | a shared variable + a condition variable | Holds the latest value; receivers can read it and wait until it changes. | M7 |
| `send_replace(v)` / `subscribe()` / `borrow_and_update()` / `changed()` | | Put a new value in / get a new receiver / read it and mark it seen / wait for the next one. | M7 |
| `Arc<UdpSocket>` | a refcounted pointer to the socket | Several tasks share one socket; it is closed when the last `Arc` goes away. | M7 |
| `/sys/class/net/<card>/ifindex` | `if_nametoindex()` | The kernel's number for a card; a re-plugged card gets a new one. | M7 |
| "no data" sentinel (`u32::MAX`), `Option` | a special value like `-1` | Keeps "nothing measured" apart from "measured 0". | M7 |
| re-key | | Renewing the session keys with a fresh handshake, so one key never encrypts too much. | M7 |

## Loss recovery (after M6)

| Term | C equivalent | One-line explanation | First seen |
|------|--------------|----------------------|------------|
| NACK ("negative acknowledgement") | | "This number never arrived, send it again"; the opposite of an ACK. | recovery |
| head-of-line blocking | | One missing message holds up everything queued behind it (our reorder buffer, until it arrives). | recovery |
| congestion signal | | A drop that tells TCP "too fast"; TCP needs it, so we drop at the tunnel entrance instead of hiding it. | recovery |
| `BTreeMap::split_off(&k)` | | Cuts a sorted map in two: returns the entries >= k (we keep those, the rest are done). | recovery |
| `BTreeMap::pop_first()` | | Removes and returns the smallest entry (the oldest message in the history). | recovery |
| `slice.as_chunks::<8>()` | a loop over `p += 8` | Views bytes as fixed-size arrays of 8 (one `u64` each), plus a leftover part. | recovery |
| `[a, b].into_iter().flatten().min()` | | Smallest of several `Option`s, ignoring the `None`s (the earliest of two deadlines). | recovery |
| `iperf3 -u -R -b 20M` | | Measures a link with UDP at a fixed rate, server -> client, and reports the loss. | recovery |
| exponential moving average (`avg * 0.875 + new * 0.125`) | same in C | A smoothed recent value: each new sample moves it 1/8 of the way. | recovery |
| `iter().copied().reduce(f64::max)` | a loop keeping the largest | Largest of a list of `f64` (`max()` doesn't exist for `f64`, because of NaN). | recovery |
| `f64::clamp(lo, hi)` | `fmin(fmax(x, lo), hi)` | Keeps a value between two limits. | recovery |
| rate adaptation (AIMD-like) | | Lower a link's rate a lot when its queue grows, raise it a little when it's short. | recovery |

## Failover (M6)

| Term | C equivalent | One-line explanation | First seen |
|------|--------------|----------------------|------------|
| `bool::then_some(x)` | `cond ? x : NULL` | Gives `Some(x)` if the bool is true, `None` if false. | M6 |
| `vec![x; n]` | `for (i = 0; i < n; i++) a[i] = x;` | A `Vec` of `n` copies of `x`. | M6 |
| `iter().copied().max()` | a loop keeping the largest value | The largest item of a list (`None` if the list is empty). | M6 |
| `Sender::try_send` | a non-blocking write | Puts a message in a channel only if there's room right now; never waits. | M6 |
| flags / bit mask (`flags & FLAG_X != 0`) | `if (flags & FLAG_X)` | One bit of a byte used as a yes/no field. | M6 |
| failover | | When a link stops working, its traffic moves to the remaining links. | M6 |
| keepalive | | Small regular messages that prove a link still works; silence = link down. | M6 |
| `trap '...' EXIT` (bash) | `atexit()` | Runs a command when the script ends, normally or not (here: NAT off). | M6 |

## Security terms (M5)

| Term | C equivalent | One-line explanation | First seen |
|------|--------------|----------------------|------------|
| key pair (private / public) | | The private key stays secret; what's locked with the public key only the private key opens. | M5 |
| X25519 | | The kind of key pair used (Curve25519), as in WireGuard and Signal. | M5 |
| Noise IK handshake | | One round trip in which both sides prove who they are and agree on two fresh secret keys. | M5 |
| AEAD (ChaCha20-Poly1305) | | Encrypts the payload and adds a 16-byte tag that proves nobody changed it. | M5 |
| nonce | | A number used only once per key; ours is the sequence number. | M5 |
| AAD (additional authenticated data) | | Bytes not encrypted but covered by the tag; ours = type + session ID + sequence. | M5 |
| replay / anti-replay window | | Sending a recorded message again; the window remembers recent sequence numbers and drops repeats. | M5 |
| bitmap | `uint64_t bits[64]` with `bits[i/64] & (1 << i%64)` | One bit per item (here: per sequence number, 1 = already seen). | M5 |

## Networking (M4)

| Term | C equivalent | One-line explanation | First seen |
|------|--------------|----------------------|------------|
| big-endian / network byte order | `htons`, `htonl` | Most significant byte first; the usual order for numbers on networks. | M4 |
| `SO_BINDTODEVICE` (`bind_device`) | `setsockopt(fd, SOL_SOCKET, SO_BINDTODEVICE, ...)` | Ties a socket to one network card so its traffic uses that link. Needs root. | M4 |
| non-blocking socket | `fcntl(fd, F_SETFL, O_NONBLOCK)` | Calls return at once instead of waiting; tokio needs this to do the waiting itself. | M4 |
| RTT (round-trip time) | | Time for a message to go there and back; measured with probes. | M4 |
| route `metric` | | Ranks several routes to the same address; the lower number wins. | M4 |
| `tc qdisc ... netem rate X delay Y` | | Makes a card slower / delayed on purpose, to imitate a real connection. | M4 |
