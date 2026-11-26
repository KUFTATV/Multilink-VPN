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
