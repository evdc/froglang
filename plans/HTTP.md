# HTTP library

Status: **design, nothing implemented.** Written 2026-12-17.

This plan is for a standard-library HTTP/1.1 client written in froglang, plus a sans-IO wire layer
that a server can share later. Syntax here is today's (`data`, `provides`, `->`). It moves to
`plans/SYNTAX.md`'s spelling along with every other `.frog` file.

## Goals

- **Pure frog.** Everything protocol-level is froglang source: URLs, headers, framing, chunked
  coding, redirects and the client loop. Rust supplies only what frog cannot reasonably do: raw
  sockets, DNS, a clock, and TLS crypto (see "The host floor").
- **Synchronous, and that is the only flavour.** `http.get(url)` blocks the calling task and
  returns a `Response`. Concurrency comes from the caller, never from the library:
  `with Scope(all) { for u in urls do spawn http.get(u) }` runs the same code on a blocking `Io`,
  a fiber scheduler or a deterministic test `Io` (`CONCURRENCY.md` "I/O"). There is no `async`
  variant and never will be.
- **A familiar top-level API.** `http.get/post/put/patch/delete/head/options` are one-line
  wrappers over `http.request`, following Requests and Go's `net/http`.
- **A sans-IO core.** `http.parse_*` and `http.serialize_*` convert between raw HTTP/1.1 bytes and
  `Request`/`Response` values. They are pure functions with no sockets or clock, so they are
  testable from string literals and reusable by a future server, proxy or recorder.

Non-goals for v1: HTTP/2 and 3, a server, a connection pool shared across tasks, cookies,
proxies, `Content-Encoding` decompression, and multipart uploads. Each is listed under "Later"
with the thing it is waiting on.

## Layering

```
std/http.frog            facade: request/get/post/..., re-exported types
std/http/client.frog     Transport trait, NetTransport, Client, redirects, timeouts      [I/O]
std/http/wire.frog       Parser state machine, parse_*, serialize_*, chunked codec      [pure]
std/http/message.frog    Request, Response, Status, Method helpers                      [pure]
std/http/headers.frog    Headers                                                         [pure]
std/url.frog             Url parse/serialize, percent-encoding, query strings            [pure]
std/encoding.frog        base64, hex                                                     [pure]
std/net.frog             dns, TcpConn: connect/read/write/close, through the ambient Io  [host]
std/tls.frog             TlsSession: sans-IO TLS state machine over rustls               [host]
```

Only `client.frog` performs I/O, and only through `std/net` and `std/tls`. That is the rule that
makes the concurrency story work. If nothing in the library blocks except calls into `std/net`,
then swapping the `Io` implementation under `std/net` changes how every HTTP call blocks, and the
library is untouched. **No host function in the HTTP path may block on its own**, apart from the
`std/net` primitives. That is also why TLS is sans-IO (below) rather than a `connect_tls` that does
its own socket reads in Rust.

## Data model

```
data Header(name: Str, value: Str)

// Ordered and multi-valued. Lookup is case-insensitive; the original case and order are kept
// for serialization. A list, not a Dict: Dict keys are single-valued, case-sensitive and unordered.
data Headers(items: List<Header> = [])
    // get(h, name): Str?          first value
    // get_all(h, name): List<Str>
    // has(h, name): Bool
    // set(mut h, name, value)     replace all values for that name
    // add(mut h, name, value)     append
    // remove(mut h, name)

data Request(
    method:  Str = "GET",          // uppercased on send; any token is allowed (WebDAV etc.)
    url:     Str,                  // absolute for a client; serialized as origin-form
    headers: Headers = Headers(),
    body:    Bytes = empty_bytes,  // see prerequisite P2
)

data Response(
    status:  Int,
    reason:  Str,
    version: Str = "HTTP/1.1",
    headers: Headers = Headers(),
    body:    Bytes = empty_bytes,
    url:     Str = "",             // the final URL, after redirects
)
    // ok(r): Bool                         200..=399, like Requests' `.ok`
    // text(r): Str | DecodeError          UTF-8; charset handling later
    // json(r) -> use json.parse(r.text()?) until generic json lands (P8)
    // raise_for_status(r): Response | StatusError
```

**A 4xx or 5xx is not an error.** Go and Requests both treat it as a successful round trip that
the server answered with an error status, and so does this library. `HttpError` covers failures
to get an answer at all. `raise_for_status()` turns a status into an error when the caller
wants that.

Function values cannot be stored (`CLOSURES.md`), so there are no hook or callback fields.
Extension points are traits (`Transport`, below).

### Errors

```
data HttpError is
      InvalidUrl(url: Str, reason: Str)
    | ConnectError(host: Str, reason: Str)       // DNS, refused, unreachable
    | TlsError(host: Str, reason: Str)
    | Timeout(phase: Str)                        // "connect" | "read" | "write"
    | ProtocolError(error: ParseError)           // the peer sent malformed HTTP
    | TooManyRedirects(url: Str, count: Int)
    | ConnectionClosed()                         // EOF before a complete message
  provides Error

data ParseError(kind: Str, offset: Int) provides Error   // kind from a fixed list; see wire.frog
data StatusError(status: Int, url: Str) provides Error
```

## Top-level API

Without default parameters (prerequisite P5), optional settings go in an `Options` struct. Struct
field defaults already work today, including `none` and `[]`:

```
data Options(
    headers:         Headers = Headers(),
    params:          List<Header> = [],     // query pairs, appended to the URL
    timeout:         Float? = 30.0,         // seconds, per phase (connect, each read)
    follow_redirects: Bool = true,
    max_redirects:   Int = 10,
    auth:            BasicAuth? = none,
)

func request(req: Request, opts: Options): Response | HttpError can Net
func get(url: Str, opts: Options): Response | HttpError can Net
func post(url: Str, body: Bytes, opts: Options): Response | HttpError can Net
// put, patch, delete, head, options: same shape
func post_json<T>(url: Str, value: T, opts: Options): Response | HttpError can Net  // after P8
func post_form(url: Str, fields: List<Header>, opts: Options): Response | HttpError can Net
```

Once P5 lands, this becomes the shape the API should freeze on, matching DESIGN.md's rule that
required arguments are positional and defaulted ones are keyword-only:

```
http.get(url)
http.get(url, headers = h, timeout = 5.0)
http.post(url, body = b, headers = h)
http.request(Request(method = "PUT", url = u, body = b))
```

Each wrapper builds a `Request` and calls `request`, which calls `Client.send` with a
default `Client<NetTransport>`. That is how `requests.get` relates to `requests.Session` and how
`http.Get` relates to `http.DefaultClient`.

### Client and Transport

```
trait Transport {
    func round_trip(mut t: Self, req: Request, opts: Options): Response | HttpError can Net
}

data NetTransport(...) provides Transport       // one connection per request in v1
data MockTransport(responses: List<Response>, seen: List<Request>) provides Transport  // for tests

data Client<T: Transport>(transport: T, defaults: Options = Options())
func send<T: Transport>(mut c: Client<T>, req: Request, opts: Options): Response | HttpError
```

`Transport` is Go's `RoundTripper`. It performs exactly one exchange, with no redirects or auth.
`Client.send` adds the policy on top: default headers, auth, the query string, redirects, and
stripping `Authorization` on cross-origin redirects. Because the policy layer is generic over the
transport, all of it can be tested against `MockTransport` with no sockets. The `TestIo` from
`CONCURRENCY.md` is a second, lower-level seam for testing `NetTransport` itself.

### Redirects

The rules follow Requests and Go. 301, 302 and 303 change the method to `GET` and drop the body,
except that a 301 or 302 on `HEAD` keeps `HEAD`. 307 and 308 keep the method and body. A relative
`Location` resolves against the current URL. `Authorization` is dropped when the origin changes.
The loop stops at `max_redirects` with `TooManyRedirects`.

## The sans-IO wire layer (`wire.frog`)

There are two levels, following h11 and httparse. The incremental parser is the primitive, and
the whole-message functions are thin drivers over it.

### Incremental parser

```
data Role is ClientSide() | ServerSide()            // which messages it reads: responses or requests

data Event is
      NeedData()
    | RequestHead(method: Str, target: Str, version: Str, headers: Headers)
    | ResponseHead(status: Int, reason: Str, version: Str, headers: Headers)
    | Data(chunk: Bytes)
    | EndOfMessage(trailers: Headers)
    | Closed()                                       // close-delimited body ended

data Parser(role: Role, state: ..., buf: Bytes, limits: Limits)

func parser(role: Role): Parser
func feed(mut p: Parser, data: Bytes)                // append input; data == empty means EOF
func next_event(mut p: Parser): Event | ParseError
func expect_response_to(mut p: Parser, method: Str)  // HEAD: the response has no body
```

The client's I/O loop is the only consumer that touches a socket. It is short:

```
write_all(conn, serialize_request(req))?
mut p = parser(ClientSide()); p.expect_response_to(req.method)
while true {                                          // P1
    match p.next_event()? {
        is NeedData()        then p.feed(conn.read(65536)?)
        is ResponseHead(...) then ...                 // skip 1xx; record the head
        is Data(c)           then push(mut chunks, c)
        is EndOfMessage(_)   then break
        is Closed()          then break
    }
}
```

### Whole-message functions

```
func parse_request(raw: Bytes): Request | ParseError
func parse_response(raw: Bytes, request_method: Str): Response | ParseError   // HEAD changes framing
func serialize_request(req: Request): Bytes           // origin-form target, adds Host / Content-Length
func serialize_response(resp: Response): Bytes
```

Each of these reads exactly one complete message. Leftover bytes are a `ParseError("trailing_data")`.
A streaming caller that needs "parse one, keep the rest" uses `Parser` directly. Separate names
rather than one overloaded `parse`, because froglang has no overloading. A later
`http.parse<Request>(raw)` with explicit type arguments (`COMPTIME.md`) could dispatch to these if
wanted. `Bytes` and `Str` both get accepted once `Str.to_bytes()` exists, so tests can write
`parse_request("GET / HTTP/1.1\r\nHost: x\r\n\r\n".to_bytes())`.

**The serialize/parse law**, property-tested like `DATA.md`'s notation law:
`parse_request(serialize_request(r))! == normalize(r)`, where `normalize` adds the headers
`serialize` inserts. The same law holds for responses.

### Protocol rules (RFC 9110 and 9112) the parser enforces

- Message framing, in order: no body for `HEAD`, 1xx, 204 or 304. Otherwise `Transfer-Encoding:
  chunked` wins, then `Content-Length`, then close-delimited (responses only). **A message with both
  `Transfer-Encoding` and `Content-Length` is rejected**, as are duplicate `Content-Length` values
  that differ. These are the request-smuggling rules, and the parser is the place to get them right
  once.
- Chunked: hex sizes, chunk extensions ignored, trailers parsed into `EndOfMessage.trailers`.
- Obsolete line folding is rejected. A bare `\n` is accepted as a line ending on input; `\r\n` is
  always written on output.
- Header names must be tokens, and values must not contain `\r`, `\n` or NUL. `serialize` checks this
  too, so a header value cannot inject a header.
- `Limits(max_head_bytes = 64 KiB, max_headers = 100, max_chunk_size_line = 1 KiB)`, with
  `ParseError` kinds for each.
- HTTP/1.0 responses are accepted. Keep-alive semantics are recorded but v1 does not reuse
  connections.

## The host floor

These are the only Rust additions. Each is a thin `#[frog_fn]` in `stdlib/`, like `fs.rs`.

| Module | Primitives | Notes |
| --- | --- | --- |
| `std/net` | `resolve(host): List<Str> \| NetError`, `connect(addr, port, timeout): TcpConn \| NetError`, `read(mut c, max): Bytes \| NetError` (empty means EOF), `write(mut c, b): Int \| NetError`, `set_read_timeout`, `close(c)` | Blocking today; routed through the ambient `Io` once `CONCURRENCY.md` stage 3 exists. No signature changes |
| `std/tls` | `client(server_name): TlsSession`, `write_plain(mut s, b)`, `take_outgoing(mut s): Bytes`, `feed_incoming(mut s, b): None \| TlsError`, `read_plain(mut s): Bytes`, `handshaking(s): Bool` | `rustls::ClientConnection` driven entirely through in-memory buffers, with `webpki-roots` for trust anchors. Bytes go to and from the socket in frog, through `std/net`, so TLS is never a hidden blocking call |
| `std/time` | `monotonic(): Float` | For overall deadlines. Per-read timeouts live in `std/net` |

TLS is the one deliberate exception to "pure frog". Writing crypto in a language with no fixed-width
integers and no constant-time story would be irresponsible. Keeping the *I/O* in frog preserves
the property that actually matters, which is that every block goes through `Io`.

## Concurrency: why the synchronous library is enough

`CONCURRENCY.md` chose stackful fibers and an ambient, swappable `Io`. Together they mean a
library written as plain blocking code needs no changes to run concurrently:

```
let pages = with Scope(all) { for u in urls do spawn http.get(u) }
let first = with Scope(race) { for m in mirrors do spawn http.get(m) }
with Deadline(5.s) { http.get(slow_url) }     // cancellation unwinds out of a blocked read
```

Here is what has to be true of this library to keep that working, and how each requirement is met:

| Requirement | How |
| --- | --- |
| Every suspension point is an `Io` call | All I/O goes through `std/net`. TLS is sans-IO. No host function in the path blocks on its own |
| Cancellation leaves no leaked fds | `TcpConn` and `TlsSession` are host resources. They are `Linear, Abort` today and enter the task resource table once NOGC step 7 lands (§3.5, §3.8) |
| No shared mutable state between tasks | The library has none. The default client is built per call. Pooling across tasks goes through `Pooling` context operations rather than a shared value (see "Connection pooling") |
| A `spawn` that runs inline under a blocking `Io` still works | Nothing in the library depends on spawned work actually running concurrently |
| Timeouts compose with `Deadline` | `Options.timeout` is a per-phase socket timeout (needed before the scheduler exists). `with Deadline` is the outer, structural bound, and both apply |

How `Io` reaches the host primitives is answered by `CONCURRENCY.md` "Context operations": `Io`
is a capability whose operations the nearest `with` node provides, and the runtime-provided
operations are the suspension points. `std/net`'s primitives call those operations. This does
not block the work here, since a blocking default `Io` gives the same signatures.

## Connection pooling

v1 opens one connection per request, as Requests' top-level functions do. Pooling across spawned
tasks is designed as a context, `CONCURRENCY.md` "Context operations", whose worked example is
this pool:

```
with http.Pool(max_per_host = 8) {
    let pages = with Scope(all) { for u in urls do spawn http.get(u) }
}
```

- `capability Pooling default NoPool { checkout, checkin, discard }`. `NetTransport` requires
  `can Pooling`. With no `Pool` in scope, the default `NoPool` connects on checkout and closes on
  checkin, which is v1's behaviour, so adding pooling later changes no call sites.
- `checkout` returns a `Lease` (`Reuse(conn)` or `Fresh(origin)`), and the *caller* connects on
  `Fresh`, because operation bodies may not do I/O.
- Connections move in and out of the pool as `Linear` values. A `PooledConn` whose request fails
  on a `?` edge is aborted, which closes it and calls `Pooling.discard`, so a connection in an
  unknown state is never reused.
- The open problem it inherits: on panic or cancel, `abort` does not run, so the pool's slot count
  leaks. The proposed `task_ended` hook is in that section's open questions.

## Prerequisites

Each item is tagged with what it blocks. **Start** means it is needed before meaningful work on
the sans-IO layer can begin. **Client** means it is needed for the I/O half. **Freeze** means it is
needed before the public API is considered stable. **Nice** means a workaround exists.

| # | Feature | Blocks | Why | Size |
| --- | --- | --- | --- | --- |
| P1 | **`while` / `loop`, with `break` and `continue`** | Start | froglang has only `for x in <list or range>`, and no tail-call elimination (a 10M-deep recursion overflows the stack today). Reading until a message is complete, chunk-by-chunk decoding and the redirect loop are all unbounded. `for _ in 0..huge` plus `return` from a helper is a hack, not a plan | Small: parser, typeck, codegen loop blocks. Liveness and `linear.rs` must handle back-edges with `break`, which is the real work |
| P2 | **`Bytes` type** | Start | HTTP bodies are arbitrary octets, but `Str` is UTF-8 and host marshalling goes through Rust `String`, so a PNG cannot round-trip. `FrogStr` is already `len + bytes`, so the runtime layout exists. Needed: a distinct type, `len`, `slice`, `find(pat, from)`, `byte_at(i): Int`, `+`, `==`, `Str.to_bytes()`, `Bytes.to_str(): Str \| DecodeError`, `Vec<u8>` ↔ `Bytes` marshalling, and possibly a `b"..."` literal. This is `DATA.md`'s deferred `Byte` item, now with a customer. A `ByteBuf`/`Sink` for O(n) accumulation (DATA stage 4) is Nice | Small to medium |
| P3 | **`std/` modules written in frog** | Start (for shipping) | Every stdlib function today is a Rust host function, and `json.` is a builtin namespace precisely to avoid needing this. Needed: `import "std/http"` resolving to sources embedded in the binary, cached compilation (or on-demand codegen, so a program that only calls `get` does not pay for the whole library at JIT time), and ideally re-exports so `std/http.frog` can present one namespace. Development can start with relative imports | Medium |
| P4 | **Host resource handles** | Client | Host functions can only return values today. A socket must be an opaque, non-copyable handle with cleanup. *Interim:* an `Int` id into a host-side table, wrapped as `data TcpConn(id: Int) provides Linear, Abort`, which works with what has shipped. *Proper:* NOGC step 7 (`Drop`, the resource table, closing on panic and cancel) | Interim: small. Step 7: already on the roadmap |
| P5 | **Default and keyword parameters** | Freeze | `func f(x: Int, y: Int = 3)` does not parse today. Without them the API is `get(url, Options())` everywhere, or two names per verb. DESIGN.md already specifies the rule | Medium: call lowering and defunctionalization interplay |
| P6 | **Mutating calls on field paths** | Nice | `c.transport.round_trip(req)` is rejected ("receiver of a mutating method must be a plain mutable binding"), and so is `f(mut c.transport)`. The workaround (move out, mutate, store back) works but pollutes `Client.send` | Small: Stage 8's `Place` paths already exist |
| P7 | **SYNTAX.md landing** | Nice (sequencing) | ~2–3k lines of frog written before the migration have to be migrated. That is mechanical, but cheaper to avoid | Already planned |
| P8 | **`json.parse` inside generic functions** | Nice | `func decode<T>(r: Response): T \| JsonError = json.parse(r.body)` still fails after COMPTIME stage 6 ("Never has no JSON form to parse", rechecked 2026-12-29). Needed for `resp.json<T>()` and `post_json<T>`. Users can call `json.parse(resp.text()?)` directly meanwhile | Small: instantiate per type, like COMPTIME templates |
| P9 | **Ambient `Io` + scheduler** (`CONCURRENCY.md` stages 2–5), then **context operations** (stage 8) for `http.Pool` | Nothing | Concurrent *use* of the library needs it, but the library itself does not change. See above | Large, already planned |

Not needed: closures (traits cover extension), `Dict` with case-insensitive keys (`Headers` is
a list), a networking runtime of any kind before P9.

**Critical path to a first `http.get("https://...")`: P1 → P2 → (P3 or relative imports) → P4
interim.** P5 should land before anyone outside the repo depends on the signatures.

## Stages

1. **`url.frog`, `encoding.frog`, `headers.frog`** (after P1 and P2). Pure. Tested against
   WHATWG URL test-vector subsets and RFC 4648 vectors.
2. **`wire.frog`**: `Parser`, `parse_*`, `serialize_*`, chunked codec. Tested on golden messages,
   on every framing and smuggling rule above, on feeding the same message split at every byte offset
   (the parser must give identical events), and on the serialize/parse law. This is the bulk of the
   protocol work, and none of it touches a socket.
3. **`message.frog` and `client.frog` over `MockTransport`**: `Client.send`, redirects, auth, query
   params, `raise_for_status`. Still no sockets.
4. **`std/net` and `NetTransport`** (after P4 interim): plain `http://` against a local test server
   started from the Rust test harness.
5. **`std/tls`**: `https://` against a local rustls server with a test CA, plus one opt-in test
   against the real internet.
6. **Facade and docs**: `std/http.frog`, a README section, the API freeze (after P5).
7. **After P9**: a test that 100 spawned `http.get`s under `TestIo` complete in a deterministic
   order, and `Deadline` cancellation mid-body with leak-check showing no fds left in the resource
   table.

## Later

| Feature | Waiting on |
| --- | --- |
| Streaming bodies: `with http.stream(req) as r { for chunk in r.chunks() ... }` | NOGC step 7 `with` protocol (second-class handle), an iteration protocol |
| Connection reuse within one task (`Session`) | Nothing hard. A `Linear` connection map inside `Client`. A struct with 2+ `Linear` fields is a known gap (roadmap) |
| Pool shared across spawned tasks (`http.Pool`) | `CONCURRENCY.md` stage 8, context operations. See "Connection pooling" |
| gzip/deflate | Pure-frog inflate (feasible, slow) or a host primitive. Until then, don't send `Accept-Encoding` |
| Cookies, proxies, multipart | Nothing. Library work |
| Server | `serialize_response` and `parse_request` already exist. Needs `listen`/`accept` in `std/net`, plus P9 to be useful |
| HTTP/2 | HPACK and framing in frog are feasible. Needs P9 for multiplexing |

## Open questions

1. ~~**Pooling under MVS.**~~ **Answered:** a `with http.Pool` context with operations. See
   "Connection pooling" and `CONCURRENCY.md` "Context operations". The other options, a host-side
   pool in `std/net` or an actor task, were set aside: the first moves logic into Rust, and the
   second pays a message round-trip per checkout and needs channels.
2. **Method as `Str` or a variant type.** `Str` matches Go and Requests and allows extension
   methods. Literal types (`SYNTAX.md` §1, "not part of this change") would allow
   `type Method = "GET" | "POST" | ...` later without breaking callers.
3. **`Response.body` eagerly read in v1.** This matches `requests.get` without `stream=True`. Is
   a size cap (`Options.max_body`) on by default?
4. **Header value type.** Header values are octets (often latin-1) in principle and ASCII in
   practice. Should they be `Str`, with non-UTF-8 values rejected by the parser, or `Bytes`? This
   plan uses `Str`, which is simpler for users, and rejects non-UTF-8 values with a `ParseError`.
