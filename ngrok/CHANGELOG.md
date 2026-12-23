## Unreleased
- Recommend access tokens with the `tunnel:start` scope instead of authtokens in the `SessionBuilder::authtoken` docs. Pass the access token to `authtoken`, or set `NGROK_AUTHTOKEN` and call `authtoken_from_env`. Authtokens still work.
- Close the session and reconnect when a heartbeat reply doesn't arrive within the heartbeat interval plus tolerance, or when the heartbeat stream fails. Before, a connection that stopped answering heartbeats without erroring, such as a half-open TCP connection or one dropped by a NAT, was never closed: the session sent no more heartbeats, never reconnected, and its tunnels stopped receiving connections.
- Heartbeat tolerances under 1 second, including zero, are treated as 1 second when deciding a heartbeat was missed, so jitter alone can't close the session.
- A heartbeat handler set with `SessionBuilder::handle_heartbeat` is now called with `None` once when a heartbeat is missed, as the session closes, rather than repeatedly while the session stays up.
- A heartbeat handler set with `SessionBuilder::handle_heartbeat` that is slow or never returns no longer stops heartbeats or keeps a missed heartbeat from closing the session. While it's running, one more latency is kept for its next call and later ones are dropped.
- If a heartbeat handler returns an error, the error is now logged and the handler keeps being called. Before, the handler was never called again, so later missed heartbeats went unreported.
- `Session::close` marks the session closed before it closes the connection, so the close can't be taken for a lost connection and start a reconnect.
- Fix a panic when connecting with both the `aws-lc-rs` and `ring` features enabled and no process default `CryptoProvider` installed. aws-lc-rs is now used.
- When only some of the host's root certificates can be loaded, use those and log the errors. It's an error only if none load.
- Require rustls 0.23.46 or later, for its security fixes.
- Update rustls-native-certs to 0.8 and drop the unmaintained `rustls-pemfile` dependency.

## 0.19.1
- Cap the wait between reconnect attempts after a session loses its connection. It starts at 50 ms and doubles up to 30 s, scaled by a random factor in [0, 1) so that sessions that drop together don't reconnect at the same moment. Before, the wait grew 50-fold per attempt with no limit: about 1 h 44 min before the fifth attempt, and a wait long enough to overflow the clock ended reconnecting for good.
- Add `SessionBuilder::reconnect_backoff`, which sets the first wait and the cap, and `SessionBuilder::reconnect_jitter`, which turns the random factor off or on.
- Closing a session ends a wait between reconnect attempts at once, so its tunnels learn of the close without waiting out the delay.
- Add `SessionBuilder::reconnect_max_attempts`, which makes a session stop reconnecting after that many failed attempts in one outage; every tunnel then receives the last attempt's error.
- Add the `ReconnectPolicy` and `ReconnectSchedule` traits and `SessionBuilder::reconnect_policy`, for deciding each wait, and when to stop, from the error of the attempt that failed. A custom policy takes precedence over the options above, and each wait it gives is kept between 1 ms and one day.
- Drop the `parking_lot` dependency.

## 0.19.0
- Move to Rust edition 2024. ngrok and muxado now use let chains, so they need Rust 1.88 or later.
- Require tokio-retry 0.3.2 or later, the first version with `RetryIf::start`.
- With `verify_upstream_tls(false)`, use the process's default rustls `CryptoProvider` rather than always aws-lc-rs.

## 0.18.0
- Add support for CEL filtering when listing resources.
- Add support for service users
- Add support for `vault_name` on Secrets
-Make `pooling_enabled` on Endpoints optional

## 0.17.0

### Breaking Changes
- **Binding is now optional**: Tests no longer hardcode `binding("public")`. The ngrok service will use its default binding configuration when not explicitly specified.
- **Binding validation**: The `binding()` method now validates input values and panics on invalid values or multiple calls.

### Added
- Added `Binding` enum with three variants: `Public`, `Internal`, and `Kubernetes`
- Added validation for binding values - only "public", "internal", and "kubernetes" are accepted (case-insensitive)
- Added `binding()` method documentation with examples for both string and typed enum usage
- Added panic behavior when `binding()` is called more than once (only one binding allowed)

### Changed
- `binding()` method now accepts both strings and the `Binding` enum via `Into<String>`
- Removed hardcoded "public" binding from all tests - bindings are now truly optional

## 0.15.0
- - Removes `hyper-proxy` and `ring` dependencies 

## 0.14.0
- - Adds `pooling_enabled` option, allowing the endpoint to pool with other endpoints with the same host/port/binding

## 0.13.1

- Preserve the `ERR_NGROK` prefix for error codes.

## 0.13.0

- Add the `NgrokError` trait
- Add the `ErrResp` type
- Change the `RpcError::Response` variant to the `ErrResp` type (from `String`)
- Implement `NgrokError` for `ErrResp`, `RpcError`, and `ConnectError`

## 0.12.4

- Add `Win32_Foundation` feature
- Update nix for rust `1.72`

## 0.12.3

- Add `session.id()`

## 0.12.2

- Updated readme and changelog

## 0.12.1

- Add source error on reconnect
- Rename repository to ngrok-rust

## 0.12.0

- Add `client_info` to SessionBuilder
- Update UserAgent generation
- Make `circuit_breaker` test more reliable

## 0.11.3

- Update stream forwarding logic
- Add `ca_cert` option to SessionBuilder
- Unpin `bstr`

## 0.11.2

- Send UserAgent when authenticating
- Update readme documentation

## 0.11.0

- Include a session close method
- Mark errors as non-exhaustive

## 0.10.2

- Update default forwards-to
- Expose OAuth Client ID/Secret setters
- Muxado: close method on the opener

## 0.10.1

- Add windows pipe support
- Require tokio rt

## 0.10.0

- Some api-breaking consistency fixes for the session builder.
- Update the connector to be more in-line with the other handlers and to support
  disconnect/reconnect error reporting.
- Add support for custom heartbeat handlers.

## 0.9.0

- Update docs to match ngrok-go
- Update the tls termination configuration methods to match those in ngrok-go
- Remove the `_string` suffix from the cidr restriction methods

## 0.8.1

- Fix cancellation bugs causing leaked muxado/ngrok sessions.

## 0.8.0

- Some breaking changes to builder method naming for consistency.
- Add dashboard command handlers

## 0.7.0

- Initial crates.io release.

## Pre-0.7.0

- There was originally a crate on crates.io named 'ngrok' that wrapped the agent
  binary. It can be found [here](https://github.com/nkconnor/ngrok).

  Thanks @nkconnor!
