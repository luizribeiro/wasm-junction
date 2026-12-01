# Streams

This example shows middleware changing both byte and typed streams in a support-ticket workflow.
The guest sends a transcript to the host in two chunks, with `ada@example.com` split between
them. The middleware uses `map_chunks_with_flush` and keeps partial matches between calls, so the
host stores the transcript with the address redacted. At end of stream, its flush callback emits
any leftover partial match unchanged, because an incomplete address isn't the email being redacted.

The host then returns a `stream<string>` of public and private tickets. The same middleware uses
`filter_items` to remove private tickets before the guest reads them, and the guest summarises only
the two visible subjects. Strings are used because Wasmtime cannot carry named record types in
application streams yet.

The support provider is linked at the component's load site, the `app.load(…)` call where each
capability is linked, so the host interface available to the component is explicit alongside the
component itself.

Run it from the repository root:

```sh
nix develop -c cargo run -p wasm-junction-example-streams
```

The output is deterministic:

```text
host stored: Customer email: [redacted email]
host stored: Issue: cannot sign in
guest summarised: 2 visible tickets: Password reset; Billing question
```

## In the browser

Run the browser test, which runs the example inside a Web Worker, in Chromium, Firefox, and
WebKit. The first run downloads each browser.

```sh
nix develop -c scripts/browser-test all -- -p wasm-junction-example-streams --lib
```

On NixOS, use `nix develop .#nixos -c …` instead.

The native entry point and browser test call the same `run` function and compare identical output.
Everything used by the example lives here: `wit/` defines the interfaces, `guest/` is the isolated
component workspace, `build.rs` builds it without WASI, `src/` contains the host and middleware,
and `tests/` checks the executable's complete output.
