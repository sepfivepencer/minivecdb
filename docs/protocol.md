# MiniVecDB wire protocol (version 1)

`mvdb serve` speaks a small binary protocol over TCP. One connection carries
any number of requests. Each request gets exactly one response, in order.
The client in `crates/mvdb-cli/src/client.rs` is about 50 lines long, and a
client in another language needs about the same.

## Framing

Every message, in both directions, is one frame:

```
 0               4        5
 +---------------+--------+------------------------------+
 | length u32 BE | op u8  | payload (length - 1 bytes)   |
 +---------------+--------+------------------------------+
```

- `length` counts the opcode byte plus the payload. It must be between 1
  and 16 MiB. A server closes the connection when the length is outside
  that range, so a bad client cannot make it allocate gigabytes.
- Integers are big-endian. `f64` is sent as its IEEE-754 bits (`u64`).
- `str` is a `u32` byte length followed by that many bytes of UTF-8.
- Request opcodes are `0x01`–`0x7f`. Response opcodes are `0x80`–`0xff`.

Why length-prefixed frames? The reader always knows how many bytes to wait
for, so a message is never parsed before it has fully arrived. Unknown
opcodes can be skipped or rejected cleanly. Text protocols that end each
message with a newline cannot carry passages that contain newlines without
escaping them.

## Requests

| op | name | payload |
|---|---|---|
| `0x01` | Hello | `version u16`, `client str` |
| `0x02` | Ping | (empty) |
| `0x03` | Sql | `sql str`: one statement |
| `0x04` | Search | `k u32`, `query str` |
| `0x05` | Ask | `k u32`, `question str` |
| `0x06` | Stats | (empty) |

`Hello` is optional. The official client sends it first to check the
version. The server clamps `k` to the range 1–100.

## Responses

| op | name | payload |
|---|---|---|
| `0x81` | Hello | `version u16`, `server str` |
| `0x82` | Pong | (empty) |
| `0x83` | Rows | `ncols u16`, `ncols × str` (column names), `nrows u32`, then `nrows × ncols` values |
| `0x84` | Affected | `n u64` (rows changed; 0 for CREATE TABLE) |
| `0x85` | Hits | `n u32`, `n × hit` |
| `0x86` | Answer | `text str`, `n u32`, `n × hit` (sources; `[1]` is the first) |
| `0x87` | Stats | `documents u64`, `passages u64`, `vectors u64`, `embedder str` |
| `0xff` | Error | `code u16`, `message str` |

A **value** is a 1-byte tag followed by its data:

| tag | type | data |
|---|---|---|
| 0 | NULL | (none) |
| 1 | INT | `i64` |
| 2 | FLOAT | `f64` |
| 3 | TEXT | `str` |
| 4 | BOOL | `u8` (0 or 1) |

A **hit** is `passage_id i64`, `score f64`, `path str`, `heading str`, `body str`.

## Error codes

| code | meaning |
|---|---|
| 1 | bad request (unknown opcode, truncated or trailing bytes). The server sends this error and then closes the connection, because it can no longer trust the byte stream. |
| 2 | unsupported protocol version |
| 3 | SQL error, or the result is larger than 16 MiB |
| 4 | search error |
| 5 | `Ask` sent, but the server was started without `--llm` |
| 6 | the LLM call failed |

All errors except code 1 leave the connection open.

## Example

`Search { k: 5, query: "wal" }`:

```
00 00 00 0c   length 12 = 1 (op) + 4 (k) + 4 (len) + 3 ("wal")
04            op Search
00 00 00 05   k = 5
00 00 00 03   string length 3
77 61 6c      "wal"
```

`Error { code: 3, message: "no" }`:

```
00 00 00 09  ff  00 03  00 00 00 02  6e 6f
```

The test `wire_layout_is_stable` in `crates/mvdb-cli/tests/protocol.rs` checks
these exact bytes, so this page cannot drift away from the code.

## Concurrency and limits

- The server runs one thread per connection, and all threads share one
  knowledge base. Reads run in parallel under strict two-phase locking.
  Writes (`INSERT`, `UPDATE`, `DELETE`) are serialized by the storage
  engine.
- A connection that sends no request for 5 minutes is closed.
- There is no authentication or TLS. The server binds to `127.0.0.1` by
  default. Do not expose it to a network you do not trust.
- Only one process should open a database file at a time. This is not
  enforced yet (there is no file lock), so while `mvdb serve` is running,
  use `mvdb remote ...` instead of opening the file directly.
