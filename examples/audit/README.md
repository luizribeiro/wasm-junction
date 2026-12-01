# Audit

This example combines a host resource, a guest-produced byte stream, and per-call data in one
small workflow.

First, the host links an audit provider directly to the component that imports it. The provider
offers a `session` resource. The guest opens one for Ada, calls its `user` method, and drops it
after the audit is complete. The tracing middleware prints the constructor, method, and
resource-drop event.

Next, the guest creates a `stream<u8>` and writes three log lines while the host's asynchronous
`audit` function reads them. Channel-open and channel-close events show the guest-to-host stream
crossing the engine boundary.

Finally, the host attaches `RequestId(42)` to the typed handle with `.with(…)`. That per-call value
follows the nested calls into the audit provider, which reads it from `cx.extensions()` and prefixes
every stored line, so each log line can be traced to the request that caused it. The final three
lines print the stored, tagged audit entries.

Run it from the repository root:

```sh
nix develop -c cargo run -p wasm-junction-example-audit
```

The output is deterministic:

```text
call host → audit-log example:audit/runner@0.1.0.run(user="Ada")
call audit-log → host example:audit/audit@0.1.0.[constructor]session(user="Ada")
return audit-log → host example:audit/audit@0.1.0.[constructor]session(own(example:audit/audit@0.1.0/session#0))
call audit-log → host example:audit/audit@0.1.0.[method]session.user(self=borrow(example:audit/audit@0.1.0/session#0))
return audit-log → host example:audit/audit@0.1.0.[method]session.user("Ada")
channel open stream#0 guest-to-host
call audit-log → host example:audit/audit@0.1.0.audit(lines=stream)
channel close stream#0 guest-to-host
return audit-log → host example:audit/audit@0.1.0.audit()
resource drop example:audit/audit@0.1.0/session#0
return host → audit-log example:audit/runner@0.1.0.run()
stored [request 42] session opened for Ada
stored [request 42] viewed dashboard
stored [request 42] session complete
```

## In the browser

Run the browser test, which runs the example inside a Web Worker, in Chromium, Firefox, and
WebKit. The first run downloads each browser.

```sh
nix develop -c scripts/browser-test all -- -p wasm-junction-example-audit --lib
```

The native entry point and the browser test call the same `run` function. In a browser, loading
the embedded component also transpiles it to JavaScript on the Worker's thread.

Everything used by the example lives here: `wit/` defines the interfaces and world, `guest/` is
the isolated component workspace, `build.rs` builds and componentizes it without WASI,
`src/bindings.rs` generates host bindings, `src/trace.rs` contains the middleware, `src/lib.rs`
runs the target-neutral workflow, and `src/main.rs` uses Tokio to print its output. `tests/` checks
the executable's complete output.
