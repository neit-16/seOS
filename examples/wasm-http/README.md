# A WASI 0.2 HTTP component for seOS

`hello_http` is a `wasi:http` handler (a component exporting `wasi:http/incoming-handler`),
written with the Bytecode Alliance's `wasi` crate. seOS's `/bin/aot` serves it (earlier,
ADR-43). It is on the seOS disk in `/usr/share/wasm/examples`.

| Path | Answer |
|---|---|
| `GET /` | A greeting |
| `GET /echo...` | The method, path and headers it was sent |
| `GET /proxy/HOST:PORT` | Fetches `http://HOST:PORT/` through `wasi:http/outgoing-handler` and says what came back. A `connect tcp HOST:PORT` rule must allow it |
| `GET /proxy-https/HOST:PORT` | The same over `https://`: the certificate must be from a trusted authority (Mozilla's roots, or `/etc/ssl/ca.pem`) |

## Building and running

```
rustup target add wasm32-wasip2
cd examples/wasm-http
cargo build --release --target wasm32-wasip2
cd ../.. && cargo xtask aot examples/wasm-http/target/wasm32-wasip2/release/hello_http.wasm
```

On seOS (components run compiled and signed, on `/bin/aot`):

```
/root> run --net 'listen tcp 80' /usr/share/wasm/examples/hello_http.wasm &
```

Then open http://localhost:8080 on the Mac (QEMU forwards it to seOS's port 80). To let it reach
the hit counter as well:

```
/root> run /usr/share/wasm/examples/counter.wasm &
/root> run --net 'listen tcp 80' --net 'connect tcp localhost:8081' /usr/share/wasm/examples/hello_http.wasm &
```

and open http://localhost:8080/proxy/localhost:8081.

`run` serves the component on the port of its one `listen tcp PORT` rule, each request in a new
instance with its own memory and CPU limits.
