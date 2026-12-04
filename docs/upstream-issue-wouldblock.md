A server write that the send buffer refuses drops the whole session

Found by running a daemon against the live network for days.

## Problem

`initiate_connection` puts the server socket in non-blocking mode:

```rust
if let Err(e) = stream.set_nonblocking(true) {
```

and `ServerActor::send_message` then writes with `write_all` and treats **any**
error as a dead connection:

```rust
if let Err(e) = stream.write_all(&message.get_buffer()) {
    error!("[server] Error writing message: {}. Disconnecting.", e);
    self.disconnect_with_error();
    return;
}
```

On a non-blocking socket a full send buffer answers `WouldBlock` — "there is no
room right now", which is backpressure, not a failure. It takes the disconnect
path and the session is gone:

```
[server] Error writing message: Resource temporarily unavailable (os error 11). Disconnecting.
```

Observed 2 times in one day and 11 times the next on an idle-ish daemon: each
one costs a full reconnect, and whatever was queued behind that frame is lost.

`flush` has the same shape, one line further down, and can come back
`WouldBlock` for the same reason.

`write_all` also hides how much was written before the error, so on the way out
the connection is left with a half-written frame and no way to tell.

The peer actor already handles exactly this — `flush_pending_write` keeps a
`pending_write` buffer, turns `WouldBlock` into "keep the rest for the next
tick", and has a `MAX_PENDING_WRITE` ceiling. The server actor has no such
buffer at all, so the two paths disagree about what backpressure means.

## Reproduction

Local listener, client socket non-blocking, the server side never reads, actor
in `Connected`. Push frames through `send_message` and watch the state:

```rust
#[test]
fn a_full_send_buffer_is_backpressure_not_a_dropped_session() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let client = std::net::TcpStream::connect(addr).unwrap();
    let (_server_side, _) = listener.accept().unwrap(); // server does not read
    client.set_nonblocking(true).unwrap();

    let mut actor = parked_actor(addr.port());
    actor.stream = Some(client);
    actor.initialize_dispatcher();
    let (tx, rx) = std::sync::mpsc::channel();
    actor.dispatcher_receiver = Some(rx);
    actor.dispatcher_sender = Some(tx);
    actor.connection_state = ConnectionState::Connected;

    let mut dropped_after = None;
    for n in 0..1000u32 {
        let mut big = Message::new();
        big.write_int32(1).write_string(&"x".repeat(4096));
        actor.send_message(big);
        if !matches!(actor.connection_state, ConnectionState::Connected) {
            dropped_after = Some(n);
            break;
        }
    }
    assert!(dropped_after.is_none(), "session dropped after {dropped_after:?} messages");
}
```

- Before: dies around the 950th frame with
  `Error writing message: Resource temporarily unavailable (os error 11). Disconnecting.`
  and `connection_state == Disconnected`.
- Expected: all 1000 frames accepted, session still `Connected`, the rest
  queued.

## Acceptance criteria

- A full send buffer defers the write instead of dropping the session
- Frame order is kept and nothing is silently discarded while the session lives
- A server that never reads cannot grow the queue without bound: past a ceiling
  the session is dropped, the way a peer that stops reading is
- Whatever was still queued when the session ends is visible in the log, not
  lost silently

## What we patched locally

We vendored 21.0.0 and brought the server path to the peer path's shape:

- `pending_write` queue, `WouldBlock => break Ok(())`, retried from `tick()`
- `MAX_PENDING_WRITE` = 32 MiB, same as the peer actor; over it,
  `disconnect_with_error`
- a byte budget per flush (256 KiB) so a fast reader cannot starve the read
  half, and a sent cursor with compaction past the halfway mark instead of
  `drain(..n)` on every tick (which is an O(n) memmove per tick on a large
  queue)
- `flush` only once the queue is empty, and `WouldBlock` on flush is
  backpressure too
- the unsent byte count is logged when the connection goes

Tests: the crate's 400 pass, and the daemon that uses it (89) pass with the
patch. Live, the session now survives a burst that previously killed it.

Happy to send this as a PR if the shape is right — say whether you would
rather keep the ceiling configurable or fixed.
