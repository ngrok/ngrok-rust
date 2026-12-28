## 0.5.5-rc.1

* Add `ShutdownHandle`, which forcibly shuts a session down: it stops the session's read and write tasks, fails its open streams and pending opens, ends `accept`, and drops the transport. Only a frame that's already being written gets a moment (250 ms) to finish. Get one from the new `Session::shutdown_handle` and `TypedSession::shutdown_handle` methods. They return `None` by default, so wrappers around a session should forward them.
* `open` fails with `RemoteGoneAway` after the remote sends a GOAWAY. Before, it returned a stream that never sent anything, so reads and writes on it could hang.
* `Heartbeat` closes the session when no reply arrives within the interval plus tolerance, or when the heartbeat stream fails: a write or read on it errors, the remote ends it, or a reply's id doesn't match the request. Accepts and opens on the `Heartbeat` then fail with `Error::SessionClosed`, and pending reads of the reply and `HeartbeatCtl::beat` calls end. The transport is dropped too if the wrapped session's `shutdown_handle` returns a handle. Before, a missed heartbeat only called the handler with `None`, and the requester waited for the reply forever.
* A reply to `HeartbeatCtl::beat` resets the deadline for the next reply, as a scheduled reply does, so a `beat` that holds up a scheduled heartbeat can't make a healthy session miss its deadline. Replies to `beat` still aren't passed to the handler.
* Heartbeat tolerances under 1 second, including zero, are treated as 1 second. Each reply's deadline is set when the previous reply arrives, so a tolerance near zero let ordinary jitter close the session.
* `HeartbeatHandler` is called with `None` once, when the session closes for a missed heartbeat. It isn't called when the session closes because the heartbeat stream failed. The `None` call runs to completion even if the `HeartbeatCtl` is dropped in the meantime.
* `HeartbeatHandler` calls run in a task of their own, one at a time, instead of in the task that times heartbeats out. A slow or stuck handler, including one that awaits `HeartbeatCtl::beat`, no longer holds up heartbeats or stops a missed one from closing the session. While a call is running, one more latency is kept for the next call and later ones are dropped; the `None` call is never dropped.
* An error returned from a `HeartbeatHandler` is now logged and ignored. Before, it ended the heartbeat check task, so the handler was never called again and missed heartbeats went unreported.
* `HeartbeatCtl::set_interval` now changes how often heartbeats are sent. Before, the new interval was used only for the timeout. A shorter interval brings the next heartbeat forward, a longer one applies after the heartbeat that's already due, and intervals under 1 ms, including zero, are treated as 1 ms.
* The heartbeat responder echoes each heartbeat whole even if it arrives in pieces, and stops when the remote ends the heartbeat stream. Before, a short read was echoed padded with zeroes, and after the remote ended the stream the responder kept echoing zeroes.
* `Heartbeat::open_typed` fails with `Error::SessionClosed` if a heartbeat is missed while it's waiting on the wrapped session.
* The length of a GOAWAY frame counts its 8 fixed bytes (last stream ID and error code) as well as its message. Before, closing a session with a message shorter than 8 bytes, including an empty one, never sent the GOAWAY, and a longer message reached the remote with its last 8 bytes cut off.

## 0.3.0

* Rework the heartbeat callback into a handler trait object.

## 0.2.0

* `Heartbeat` no longer `(Ref)?UnwindSafe`. Technically a breaking change,
therefore bumping its minor version.


## 0.1.0

* Initial Public Release