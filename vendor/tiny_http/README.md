# tiny_http 0.12.0, with two fixes

A copy of [tiny_http](https://github.com/tiny-http/tiny-http) 0.12.0 (MIT or Apache-2.0), the newest
release when this was made. `[patch.crates-io]` in the main `Cargo.toml` puts it in place of the
published one. Left out: its tests folder, examples and benches, and the dependencies only they need.

What differs in `src`:

- `util/equal_reader.rs`: a request body that wasn't read to its end is skipped in small steps.
  Before, memory was reserved for all that was announced and missing, so a single message without a
  token, or a large upload that broke off, could end the program.
- `client.rs`: a request's first line and headers may take 64 KB together. Before, there was no limit.
- `lib.rs`: Clippy and warnings about unused code are off, as this isn't our code.

Once a release of tiny_http has both fixes, this folder and the patch entry can go.
