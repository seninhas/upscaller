# tiny_http 0.12.0, with fixes

A copy of [tiny_http](https://github.com/tiny-http/tiny-http) 0.12.0 (MIT or Apache-2.0), the newest
release when this was made. `[patch.crates-io]` in the main `Cargo.toml` puts it in place of the
published one. Left out: its tests folder, examples and benches, and the dependencies only they need.

What differs in `src`:

- `util/equal_reader.rs`: a request body that wasn't read to its end is skipped in small steps.
  Before, memory was reserved for all that was announced and missing, so a single message without a
  token, or a large upload that broke off, could end the program.
- `client.rs`: a request's first line and headers may take 64 KB together. Before, there was no limit.
- `util/seats.rs` (new), `util/refined_tcp_stream.rs`, `connection.rs`, `lib.rs`: a connection on which
  nothing arrives for 60 s while something is waited for counts as closed, and one address may have 64
  open at a time (256 in all). Before, a phone that left the network in the middle of an upload held it
  open forever. `Server::http_within` sets other limits.
- `lib.rs`: a client that hangs up before it was let in no longer ends the server, and neither does
  running out of handles.
- `lib.rs`: Clippy and warnings about unused code are off, as this isn't our code.

Once a release of tiny_http has all of them, this folder and the patch entry can go.
