//! Heartbeating [TypedSession] wrapper.
//!
//! This can be used to wrap a [TypedSession] to provide heartbeating
//! functionality. The wrapper will start a background task to send heartbeats
//! to the remote via a dedicated heartbeat stream. It will also accept incoming
//! heartbeat streams and start a task to reply to them.

use std::{
    error::Error as StdError,
    io,
    sync::{
        Arc,
        atomic::{
            AtomicU64,
            Ordering,
        },
    },
    time::Duration,
};

use async_trait::async_trait;
use futures::{
    future::select,
    prelude::*,
};
use tokio::{
    io::{
        AsyncReadExt,
        AsyncWriteExt,
    },
    runtime::Handle,
    select,
    sync::{
        Notify,
        mpsc,
        oneshot,
    },
};
use tokio_util::sync::CancellationToken;

use crate::{
    errors::Error,
    session::ShutdownHandle,
    typed::{
        StreamType,
        TypedAccept,
        TypedOpenClose,
        TypedSession,
        TypedStream,
    },
};

const HEARTBEAT_TYPE: StreamType = StreamType::clamp(0xFFFFFFFF);

// The shortest interval between scheduled heartbeats. Shorter intervals,
// including zero, are raised to this, both for sending heartbeats and for
// timing them out.
const MIN_INTERVAL: Duration = Duration::from_millis(1);

// The smallest tolerance. The deadline for a reply is set when the previous
// reply arrives, but heartbeats are sent on a fixed schedule, so each reply
// may come back at most `tolerance` later than the one before. Below this,
// ordinary jitter would close a healthy session, so smaller tolerances,
// including zero, are raised to this.
const MIN_TOLERANCE: Duration = Duration::from_secs(1);

// A heartbeat reply, sent from the requester to the check task.
struct Reply {
    latency: Duration,
    // The interval the next scheduled heartbeat follows.
    interval: Duration,
    // Whether to pass the latency to the handler. Replies to
    // `HeartbeatCtl::beat` go to its caller instead, but they still show that
    // the remote is alive.
    report: bool,
}

/// Wrapper for a muxado [TypedSession] that adds heartbeating over a dedicated
/// typed stream.
pub struct Heartbeat<S> {
    runtime: Handle,
    drop_waiter: awaitdrop::Waiter,
    typ: StreamType,
    // Cancelled when a heartbeat is missed. Once cancelled, the session is
    // considered dead: accepts and opens fail with [Error::SessionClosed].
    dead: CancellationToken,
    inner: S,
}

/// Controller for the heartbeat task.
///
/// Allows owners to change the heartbeat timing at runtime and to explicitly
/// request heartbeats. When dropped, cancels the heartbeat tasks.
pub struct HeartbeatCtl {
    // Implicitly used to cancel the heartbeat tasks.
    #[allow(dead_code)]
    dropref: awaitdrop::Ref,
    durations: Arc<(AtomicU64, AtomicU64)>,
    // Wakes the requester so it picks up a new interval right away.
    interval_changed: Arc<Notify>,
    on_demand: mpsc::Sender<oneshot::Sender<Duration>>,
}

/// A handler called on every heartbeat with the latency for that beat.
#[async_trait]
pub trait HeartbeatHandler: Send + Sync + 'static {
    /// Handle the heartbeat
    ///
    /// A `None` latency implies that the timeout was reached before the
    /// heartbeat reply was received. At that point the session has already
    /// been closed, and the handler won't be called again.
    ///
    /// An error returned from this is logged and otherwise ignored: it
    /// doesn't stop heartbeats or close the session.
    ///
    /// Calls are made from a task of their own, one at a time, so a slow
    /// handler doesn't hold up heartbeats or the timeout. While a call is
    /// running, the latency of one more heartbeat is kept for the next call
    /// and any after it are dropped. The `None` call is never dropped.
    async fn handle_heartbeat(&self, latency: Option<Duration>) -> Result<(), Box<dyn StdError>>;
}

#[async_trait]
impl<T, F> HeartbeatHandler for T
where
    T: Fn(Option<Duration>) -> F + Send + Sync + 'static,
    F: Future<Output = Result<(), Box<dyn StdError>>> + Send,
{
    async fn handle_heartbeat(&self, latency: Option<Duration>) -> Result<(), Box<dyn StdError>> {
        self(latency).await
    }
}

/// The heartbeat task configuration.
pub struct HeartbeatConfig {
    /// The interval on which heartbeats will be sent.
    pub interval: Duration,
    /// The amount of time past a missed heartbeat that the other side will be
    /// considered dead. Once it is, the session is closed. Tolerances under 1
    /// second, including zero, are treated as 1 second.
    pub tolerance: Duration,
    /// An optional callback to run when a heartbeat is received.
    pub handler: Option<Arc<dyn HeartbeatHandler>>,
}

impl Default for HeartbeatConfig {
    fn default() -> Self {
        HeartbeatConfig {
            interval: Duration::from_secs(10),
            tolerance: Duration::from_secs(15),
            handler: None,
        }
    }
}

impl<S> Heartbeat<S>
where
    S: TypedSession + 'static,
{
    /// Wrap a typed session and start the heartbeat task.
    /// Returns an error if the stream can't be opened.
    pub async fn start(sess: S, cfg: HeartbeatConfig) -> Result<(Self, HeartbeatCtl), io::Error> {
        let (dropref, drop_waiter) = awaitdrop::awaitdrop();
        let dead = CancellationToken::new();
        let shutdown = sess.shutdown_handle();

        let mut hb = Heartbeat {
            runtime: Handle::current(),
            drop_waiter: drop_waiter.clone(),
            typ: HEARTBEAT_TYPE,
            dead: dead.clone(),
            inner: sess,
        };

        let (dtx, drx) = mpsc::channel(1);
        let (mtx, mrx) = mpsc::channel(1);
        let mut ctl = HeartbeatCtl {
            dropref,
            durations: Arc::new((
                (cfg.interval.as_nanos() as u64).into(),
                (cfg.tolerance.as_nanos() as u64).into(),
            )),
            interval_changed: Arc::new(Notify::new()),
            on_demand: dtx,
        };

        let stream = hb
            .inner
            .open_typed(hb.typ)
            .await
            .map_err(|_| io::ErrorKind::ConnectionReset)?;

        ctl.start_requester(
            stream,
            drx,
            mtx,
            dead.clone(),
            shutdown.clone(),
            drop_waiter.wait(),
        )
        .await?;
        ctl.start_check(mrx, cfg.handler, dead, shutdown, drop_waiter.wait())?;

        Ok((hb, ctl))
    }
}

impl HeartbeatCtl {
    /// Explicitly request a heartbeat and return the latency.
    pub async fn beat(&self) -> Result<Duration, io::Error> {
        let (tx, rx) = oneshot::channel();
        self.on_demand
            .send(tx)
            .await
            .map_err(|_| io::ErrorKind::NotConnected)?;
        rx.await.map_err(|_| io::ErrorKind::ConnectionReset.into())
    }

    /// Change the heartbeat interval.
    ///
    /// If the new interval would make a heartbeat due sooner, the next one is
    /// brought forward; otherwise it's sent as already scheduled and the new
    /// interval applies from then on. Heartbeats are sent at most once a
    /// millisecond.
    pub fn set_interval(&self, interval: Duration) {
        self.durations
            .0
            .store(interval.as_nanos() as u64, Ordering::Relaxed);
        self.interval_changed.notify_one();
    }

    /// Change the heartbeat tolerance. Tolerances under 1 second, including
    /// zero, are treated as 1 second.
    pub fn set_tolerance(&self, tolerance: Duration) {
        self.durations
            .1
            .store(tolerance.as_nanos() as u64, Ordering::Relaxed);
    }

    fn start_check(
        &mut self,
        mut mark: mpsc::Receiver<Reply>,
        cb: Option<Arc<dyn HeartbeatHandler>>,
        dead: CancellationToken,
        shutdown: Option<ShutdownHandle>,
        dropped: awaitdrop::WaitFuture,
    ) -> Result<(), io::Error> {
        // After the first reply, the interval comes from the requester, not
        // from `durations`: it's the one the next heartbeat was scheduled
        // with. `durations` can hold an interval the requester never acted
        // on, when it changed twice before the requester woke up.
        let (mut interval, mut tolerance) = self.get_durations();
        let durations = self.durations.clone();

        // Why the check loop ended.
        enum Ended {
            // The heartbeat is being torn down, or the requester has already
            // dealt with a failed heartbeat stream.
            Quietly,
            TimedOut,
        }

        // The handler runs in a task of its own, one call at a time, so a
        // slow or stuck handler can't stop this task from watching the
        // deadline, nor stall the requester, which waits for this task to
        // take each reply. That includes a handler that calls
        // `HeartbeatCtl::beat`, whose replies come through this task too.
        // While a call is running, one latency waits for it and later ones
        // are dropped.
        let reports = cb.map(|cb| {
            let (tx, mut rx) = mpsc::channel::<Option<Duration>>(1);
            // Not stopped when the heartbeat is dropped: what follows a missed
            // heartbeat closes the session, which usually makes its owner drop
            // the heartbeat, for example to reconnect. That mustn't cut short
            // the handler's last call. The task ends once this side is gone
            // and the queue is empty.
            tokio::spawn(async move {
                while let Some(latency) = rx.recv().await {
                    // A failing handler says nothing about whether the
                    // connection is alive. Closing the session over it would
                    // make a handler that always fails reconnect as fast as
                    // the network allows.
                    if let Err(error) = cb.handle_heartbeat(latency).await {
                        tracing::warn!(%error, "heartbeat handler error");
                    }
                }
            });
            tx
        });

        tokio::spawn(async move {
            let check = async {
                let mut deadline = tokio::time::Instant::now() + interval + tolerance;
                loop {
                    match tokio::time::timeout_at(deadline, mark.recv()).await {
                        Ok(Some(reply)) => {
                            interval = reply.interval;
                            if reply.report
                                && let Some(reports) = &reports
                                && reports.try_send(Some(reply.latency)).is_err()
                            {
                                tracing::debug!("heartbeat handler busy, latency dropped");
                            }
                        }
                        // The requester exited. Either the heartbeat stream
                        // failed, in which case the requester has already
                        // closed the session, or the heartbeat is being torn
                        // down. Either way this isn't a missed heartbeat, so
                        // exit without reporting one.
                        Ok(None) => return Ended::Quietly,
                        Err(_) => {
                            tracing::warn!(
                                ?interval,
                                ?tolerance,
                                "heartbeat timeout, closing session"
                            );
                            return Ended::TimedOut;
                        }
                    };

                    tolerance = get_durations(&durations).1;
                    deadline = tokio::time::Instant::now() + interval + tolerance;
                }
            };
            // Only the loop stops when the heartbeat is dropped, for the same
            // reason the handler task doesn't.
            let ended = select! {
                ended = check => ended,
                _ = dropped => Ended::Quietly,
            };

            if matches!(ended, Ended::TimedOut) {
                // The deadline passed without a heartbeat reply. As in the Go
                // implementation, consider the session dead and close it so
                // that accept fails and owners can reconnect.
                dead.cancel();
                if let Some(shutdown) = shutdown {
                    shutdown.shutdown();
                }
                // Unlike a latency, this is never dropped: wait for room
                // behind the call that's running and any latency queued.
                if let Some(reports) = &reports {
                    let _ = reports.send(None).await;
                }
            }
            tracing::debug!("check exited");
        });

        Ok(())
    }

    async fn start_requester(
        &mut self,
        mut stream: TypedStream,
        mut on_demand: mpsc::Receiver<oneshot::Sender<Duration>>,
        mark: mpsc::Sender<Reply>,
        dead: CancellationToken,
        shutdown: Option<ShutdownHandle>,
        drop_waiter: awaitdrop::WaitFuture,
    ) -> Result<(), io::Error> {
        let mut interval = self.get_durations().0;
        // When the last scheduled heartbeat was sent, and when the next one
        // is due. The first is due right away.
        let mut last_tick = tokio::time::Instant::now();
        let mut next_tick = last_tick;
        let durations = self.durations.clone();
        let interval_changed = self.interval_changed.clone();

        // The heartbeat stream failed, so no more heartbeats can be sent.
        // Close the session rather than waiting for the check task to time
        // out on a session that can no longer be monitored.
        let fail_dead = dead.clone();
        let fail = move |reason: &str| {
            if !fail_dead.is_cancelled() {
                tracing::debug!(reason, "heartbeat stream failed, closing session");
            }
            fail_dead.cancel();
            if let Some(shutdown) = &shutdown {
                shutdown.shutdown();
            }
        };

        tokio::spawn(
            select(
                async move {
                    loop {
                        let mut resp_chan: Option<oneshot::Sender<Duration>> = None;

                        // Pick up interval changes. The check task's current
                        // deadline is based on the interval sent with the
                        // last reply, so the heartbeat that's already due is
                        // never pushed back: a new interval can only bring it
                        // forward, and no earlier than now. Later ones follow
                        // the new interval.
                        let new_interval = get_durations(&durations).0;
                        if new_interval != interval {
                            interval = new_interval;
                            let rescheduled =
                                (last_tick + interval).max(tokio::time::Instant::now());
                            next_tick = next_tick.min(rescheduled);
                        }

                        let mut scheduled = false;
                        select! {
                            _ = dead.cancelled() => return,
                            // Loop around to pick up the new interval.
                            _ = interval_changed.notified() => continue,
                            // on_demand only closes when the HeartbeatCtl is
                            // dropped, which tears the heartbeat down.
                            c = on_demand.recv() => match c {
                                Some(c) => resp_chan = Some(c),
                                None => return,
                            },
                            _ = tokio::time::sleep_until(next_tick) => scheduled = true,
                        }
                        if scheduled {
                            last_tick = tokio::time::Instant::now();
                            next_tick = last_tick + interval;
                        }

                        tracing::debug!("sending heartbeat");

                        let start = std::time::Instant::now();
                        let id: i32 = rand::random();

                        if stream.write_all(&id.to_be_bytes()[..]).await.is_err() {
                            fail("error writing heartbeat");
                            return;
                        }

                        let mut resp_bytes = [0u8; 4];

                        tracing::debug!("waiting for response");

                        // The read has no timeout of its own: the check task
                        // closes the session if no reply arrives within
                        // interval + tolerance, which cancels this read.
                        select! {
                            _ = dead.cancelled() => {
                                tracing::debug!("session dead, abandoning heartbeat");
                                return;
                            }
                            res = stream.read_exact(&mut resp_bytes[..]) => if res.is_err() {
                                fail("error reading heartbeat response");
                                return;
                            }
                        }

                        tracing::debug!("got response");

                        let resp_id = i32::from_be_bytes(resp_bytes);

                        if id != resp_id {
                            fail("heartbeat response id mismatch");
                            return;
                        }

                        let latency = std::time::Instant::now() - start;

                        // Any reply, scheduled or on-demand, shows the remote
                        // is alive, so every one resets the check task's
                        // deadline. Otherwise an on-demand heartbeat that
                        // delays a scheduled one could close a healthy
                        // session. The next scheduled heartbeat is due at most
                        // `interval` from now, and interval changes only bring
                        // it forward: send the interval so the deadline
                        // follows the same schedule.
                        let report = match resp_chan {
                            Some(resp_chan) => {
                                let _ = resp_chan.send(latency);
                                false
                            }
                            None => true,
                        };
                        let _ = mark
                            .send(Reply {
                                latency,
                                interval,
                                report,
                            })
                            .await;
                    }
                }
                .boxed(),
                drop_waiter,
            )
            .then(|_| async move {
                tracing::debug!("requester exited");
            }),
        );

        Ok(())
    }

    fn get_durations(&self) -> (Duration, Duration) {
        get_durations(&self.durations)
    }
}

fn start_responder(rt: &Handle, mut stream: TypedStream, drop_waiter: awaitdrop::WaitFuture) {
    rt.spawn(select(
        async move {
            loop {
                let mut buf = [0u8; 4];
                if let Err(e) = stream.read_exact(&mut buf[..]).await {
                    tracing::debug!(?e, "heartbeat responder exiting");
                    return;
                }
                if let Err(e) = stream.write_all(&buf[..]).await {
                    tracing::debug!(?e, "heartbeat responder exiting");
                    return;
                }
            }
        }
        .boxed(),
        drop_waiter,
    ));
}

#[async_trait]
impl<S> TypedAccept for Heartbeat<S>
where
    S: TypedAccept + Send,
{
    async fn accept_typed(&mut self) -> Result<TypedStream, Error> {
        loop {
            let stream = select! {
                biased;
                _ = self.dead.cancelled() => return Err(Error::SessionClosed),
                res = self.inner.accept_typed() => res?,
            };
            let typ = stream.typ();

            if typ == self.typ {
                start_responder(&self.runtime, stream, self.drop_waiter.wait());
                continue;
            }

            return Ok(stream);
        }
    }
}

#[async_trait]
impl<S> TypedOpenClose for Heartbeat<S>
where
    S: TypedOpenClose + Send,
{
    async fn open_typed(&mut self, typ: StreamType) -> Result<TypedStream, Error> {
        // Don't open a heartbeat stream manually
        if typ == self.typ {
            return Err(Error::StreamRefused);
        }

        select! {
            biased;
            _ = self.dead.cancelled() => Err(Error::SessionClosed),
            res = self.inner.open_typed(typ) => res,
        }
    }

    async fn close(&mut self, error: Error, msg: String) -> Result<(), Error> {
        self.inner.close(error, msg).await
    }
}

impl<S> TypedSession for Heartbeat<S>
where
    S: TypedSession + Send,
    S::TypedAccept: Send,
    S::TypedOpen: Send,
{
    type TypedAccept = Heartbeat<S::TypedAccept>;
    type TypedOpen = Heartbeat<S::TypedOpen>;

    fn split_typed(self) -> (Self::TypedOpen, Self::TypedAccept) {
        let drop_waiter = self.drop_waiter;
        let typ = self.typ;
        let runtime = self.runtime;
        let dead = self.dead;
        let (open, accept) = self.inner.split_typed();
        (
            Heartbeat {
                runtime: runtime.clone(),
                drop_waiter: drop_waiter.clone(),
                typ,
                dead: dead.clone(),
                inner: open,
            },
            Heartbeat {
                runtime,
                drop_waiter,
                typ,
                dead,
                inner: accept,
            },
        )
    }

    fn shutdown_handle(&self) -> Option<ShutdownHandle> {
        self.inner.shutdown_handle()
    }
}

fn get_durations(durations: &Arc<(AtomicU64, AtomicU64)>) -> (Duration, Duration) {
    (
        Duration::from_nanos(durations.0.load(Ordering::Relaxed)).max(MIN_INTERVAL),
        Duration::from_nanos(durations.1.load(Ordering::Relaxed)).max(MIN_TOLERANCE),
    )
}

#[cfg(test)]
mod test {
    use std::sync::Mutex;

    use tokio::io::duplex;

    use super::*;
    use crate::{
        SessionBuilder,
        typed::Typed,
    };

    fn config(handler: Option<Arc<dyn HeartbeatHandler>>) -> HeartbeatConfig {
        HeartbeatConfig {
            interval: Duration::from_secs(1),
            tolerance: Duration::from_secs(1),
            handler,
        }
    }

    type Calls = Arc<Mutex<Vec<Option<Duration>>>>;

    fn recorder() -> (Arc<dyn HeartbeatHandler>, Calls) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let c = calls.clone();
        let handler = move |lat: Option<Duration>| {
            c.lock().unwrap().push(lat);
            async { Ok::<(), Box<dyn StdError>>(()) }
        };
        (Arc::new(handler), calls)
    }

    /// A remote that never answers heartbeats gets the session closed within
    /// interval + tolerance: accept fails, open fails, open streams fail, the
    /// transport is dropped, and the handler is told once.
    #[tokio::test(start_paused = true)]
    async fn missed_heartbeat_closes_session() {
        let (left, right) = duplex(64 * 1024);
        // The remote accepts streams but never answers anything on them.
        let mut server = Typed::new(SessionBuilder::new(left).server().start());
        let held = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok(stream) = server.accept_typed().await {
                held.push(stream);
            }
            // accept fails once the client drops the transport.
        });

        let (handler, calls) = recorder();
        let client = Typed::new(SessionBuilder::new(right).client().start());
        let (hb, _ctl) = Heartbeat::start(client, config(Some(handler)))
            .await
            .unwrap();
        let (mut open, mut accept) = hb.split_typed();
        let mut user_stream = open.open_typed(StreamType::clamp(1)).await.unwrap();
        user_stream.write_all(b"hi").await.unwrap();

        let start = tokio::time::Instant::now();
        let res = tokio::time::timeout(Duration::from_secs(60), accept.accept_typed())
            .await
            .expect("accept should fail after a missed heartbeat");
        assert!(matches!(res, Err(Error::SessionClosed)));
        assert!(start.elapsed() <= Duration::from_secs(2) + Duration::from_millis(10));

        assert!(matches!(
            open.open_typed(StreamType::clamp(1)).await,
            Err(Error::SessionClosed)
        ));

        // A stream from the dead session doesn't hang.
        let mut buf = Vec::new();
        let read = tokio::time::timeout(Duration::from_secs(1), user_stream.read_to_end(&mut buf))
            .await
            .expect("stream read should not hang after the session closes");
        assert!(read.is_err() || buf.is_empty(), "{read:?}");

        // The transport is closed, so the remote sees the session end.
        tokio::time::timeout(Duration::from_secs(1), held)
            .await
            .expect("remote should see the transport close")
            .unwrap();

        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(*calls.lock().unwrap(), vec![None]);
    }

    /// A remote that answers heartbeats keeps the session alive.
    #[tokio::test(start_paused = true)]
    async fn answered_heartbeats_keep_session() {
        let (left, right) = duplex(64 * 1024);
        let server = Typed::new(SessionBuilder::new(left).server().start());
        let (mut server, _server_ctl) = Heartbeat::start(server, config(None)).await.unwrap();
        tokio::spawn(async move { while server.accept_typed().await.is_ok() {} });

        let (handler, calls) = recorder();
        let client = Typed::new(SessionBuilder::new(right).client().start());
        let (mut hb, ctl) = Heartbeat::start(client, config(Some(handler)))
            .await
            .unwrap();

        let res = tokio::time::timeout(Duration::from_secs(30), hb.accept_typed()).await;
        assert!(res.is_err(), "session should stay open");
        ctl.beat().await.expect("on-demand heartbeat");

        let calls = calls.lock().unwrap();
        assert!(calls.len() >= 25, "{}", calls.len());
        assert!(calls.iter().all(Option::is_some), "{calls:?}");
    }

    /// An on-demand heartbeat doesn't hang when the remote never answers.
    #[tokio::test(start_paused = true)]
    async fn beat_fails_after_missed_heartbeat() {
        let (left, right) = duplex(64 * 1024);
        let mut server = Typed::new(SessionBuilder::new(left).server().start());
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok(stream) = server.accept_typed().await {
                held.push(stream);
            }
        });

        let client = Typed::new(SessionBuilder::new(right).client().start());
        let (_hb, ctl) = Heartbeat::start(client, config(None)).await.unwrap();
        let res = tokio::time::timeout(Duration::from_secs(60), ctl.beat())
            .await
            .expect("beat should not hang");
        assert!(res.is_err(), "{res:?}");
    }

    /// A local graceful close or a remote disconnect isn't reported to the
    /// handler as a missed heartbeat.
    #[tokio::test(start_paused = true)]
    async fn close_is_not_a_missed_heartbeat() {
        for local in [true, false] {
            let (left, right) = duplex(64 * 1024);
            let server = Typed::new(SessionBuilder::new(left).server().start());
            let (server, _server_ctl) = Heartbeat::start(server, config(None)).await.unwrap();
            let (mut server_open, mut server_accept) = server.split_typed();
            // Accepting runs the server's heartbeat responder.
            tokio::spawn(async move { while server_accept.accept_typed().await.is_ok() {} });
            let (server_closed_tx, server_closed_rx) = oneshot::channel::<()>();
            if !local {
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(1500)).await;
                    let _ = server_open.close(Error::None, "bye".into()).await;
                    let _ = server_closed_tx.send(());
                });
            }

            let (handler, calls) = recorder();
            let client = Typed::new(SessionBuilder::new(right).client().start());
            let (mut hb, _ctl) = Heartbeat::start(client, config(Some(handler)))
                .await
                .unwrap();
            if local {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                hb.close(Error::None, "bye".into()).await.unwrap();
            } else {
                server_closed_rx.await.unwrap();
            }
            let res = tokio::time::timeout(Duration::from_secs(10), hb.accept_typed()).await;
            assert!(
                matches!(res, Ok(Err(_))),
                "local={local}: accept should fail"
            );

            tokio::time::sleep(Duration::from_secs(30)).await;
            let calls = calls.lock().unwrap();
            assert!(!calls.is_empty(), "local={local}");
            assert!(
                calls.iter().all(Option::is_some),
                "local={local}: close isn't a missed heartbeat: {calls:?}"
            );
        }
    }

    /// Changing the interval at runtime, up or down, doesn't make a healthy
    /// session time out.
    #[tokio::test(start_paused = true)]
    async fn set_interval_keeps_session() {
        for (from, to) in [(10, 1), (1, 10)] {
            let (left, right) = duplex(64 * 1024);
            let server = Typed::new(SessionBuilder::new(left).server().start());
            let (mut server, _server_ctl) = Heartbeat::start(server, config(None)).await.unwrap();
            tokio::spawn(async move { while server.accept_typed().await.is_ok() {} });

            let (handler, calls) = recorder();
            let client = Typed::new(SessionBuilder::new(right).client().start());
            let cfg = HeartbeatConfig {
                interval: Duration::from_secs(from),
                tolerance: Duration::from_secs(2),
                handler: Some(handler),
            };
            let (mut hb, ctl) = Heartbeat::start(client, cfg).await.unwrap();

            tokio::time::sleep(Duration::from_millis(500)).await;
            ctl.set_interval(Duration::from_secs(to));

            let res = tokio::time::timeout(Duration::from_secs(60), hb.accept_typed()).await;
            assert!(res.is_err(), "{from}s -> {to}s: session should stay open");
            let calls = calls.lock().unwrap();
            assert!(
                calls.iter().all(Option::is_some),
                "{from}s -> {to}s: {calls:?}"
            );
            let expected = 60 / to.max(1) as usize;
            assert!(
                calls.len() + 2 >= expected,
                "{from}s -> {to}s: expected about {expected} beats, got {}",
                calls.len()
            );
        }
    }

    /// A client with the given interval and tolerance, and a server that
    /// answers its heartbeats. The server sends none of its own, so the
    /// client doesn't have to keep accepting for the session to stay up.
    async fn healthy_pair(
        interval: Duration,
        tolerance: Duration,
    ) -> (Heartbeat<Typed<crate::MuxadoSession>>, HeartbeatCtl, Calls) {
        slow_pair(interval, tolerance, |_| Duration::ZERO).await
    }

    /// Like [healthy_pair], but the server waits `delay(n)` before answering
    /// the `n`th heartbeat, counting from zero.
    async fn slow_pair(
        interval: Duration,
        tolerance: Duration,
        delay: fn(usize) -> Duration,
    ) -> (Heartbeat<Typed<crate::MuxadoSession>>, HeartbeatCtl, Calls) {
        let (handler, calls) = recorder();
        let (hb, ctl) = pair_with_handler(interval, tolerance, delay, handler).await;
        (hb, ctl, calls)
    }

    /// Like [slow_pair], with the given handler.
    async fn pair_with_handler(
        interval: Duration,
        tolerance: Duration,
        delay: fn(usize) -> Duration,
        handler: Arc<dyn HeartbeatHandler>,
    ) -> (Heartbeat<Typed<crate::MuxadoSession>>, HeartbeatCtl) {
        let (left, right) = duplex(64 * 1024);
        let mut server = Typed::new(SessionBuilder::new(left).server().start());
        tokio::spawn(async move {
            while let Ok(mut stream) = server.accept_typed().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4];
                    let mut n = 0;
                    while stream.read_exact(&mut buf).await.is_ok() {
                        tokio::time::sleep(delay(n)).await;
                        n += 1;
                        if stream.write_all(&buf).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });

        let client = Typed::new(SessionBuilder::new(right).client().start());
        let cfg = HeartbeatConfig {
            interval,
            tolerance,
            handler: Some(handler),
        };
        Heartbeat::start(client, cfg).await.unwrap()
    }

    /// A handler that awaits several `beat` calls in a row doesn't deadlock
    /// the heartbeat. Replies to `beat` pass through the check task, so with
    /// the handler run inline there, the requester blocked handing over the
    /// second reply and the third `beat` was never answered.
    #[tokio::test(start_paused = true)]
    async fn handler_awaiting_beats_doesnt_deadlock() {
        let ctl_slot: Arc<std::sync::OnceLock<HeartbeatCtl>> = Default::default();
        let beats: Arc<Mutex<Vec<bool>>> = Default::default();
        let (slot, b) = (ctl_slot.clone(), beats.clone());
        let handler = move |lat: Option<Duration>| {
            let (slot, b) = (slot.clone(), b.clone());
            async move {
                // Only on the first call, once the test has handed over the
                // HeartbeatCtl.
                if lat.is_some()
                    && b.lock().unwrap().is_empty()
                    && let Some(ctl) = slot.get()
                {
                    for _ in 0..3 {
                        let ok = ctl.beat().await.is_ok();
                        b.lock().unwrap().push(ok);
                    }
                }
                Ok::<(), Box<dyn StdError>>(())
            }
        };
        let (mut hb, ctl) = pair_with_handler(
            Duration::from_secs(1),
            Duration::from_secs(1),
            |_| Duration::ZERO,
            Arc::new(handler),
        )
        .await;
        assert!(ctl_slot.set(ctl).is_ok());

        let res = tokio::time::timeout(Duration::from_secs(10), hb.accept_typed()).await;
        assert!(res.is_err(), "session should stay open");
        assert_eq!(*beats.lock().unwrap(), vec![true, true, true]);
    }

    /// A handler that never returns doesn't stop a missed heartbeat from
    /// closing the session. With the handler run inline in the check task,
    /// the deadline was never looked at again.
    #[tokio::test(start_paused = true)]
    async fn stuck_handler_doesnt_stop_timeout() {
        let handler = |lat: Option<Duration>| async move {
            if lat.is_some() {
                std::future::pending::<()>().await;
            }
            Ok::<(), Box<dyn StdError>>(())
        };
        // The remote answers the first heartbeat and then goes quiet.
        let (mut hb, _ctl) = pair_with_handler(
            Duration::from_secs(1),
            Duration::from_secs(1),
            |n| {
                if n == 0 {
                    Duration::ZERO
                } else {
                    Duration::from_secs(3600)
                }
            },
            Arc::new(handler),
        )
        .await;

        let start = tokio::time::Instant::now();
        let res = tokio::time::timeout(Duration::from_secs(60), hb.accept_typed())
            .await
            .expect("accept should fail after a missed heartbeat");
        assert!(matches!(res, Err(Error::SessionClosed)));
        assert!(
            start.elapsed() <= Duration::from_secs(2) + Duration::from_millis(10),
            "{:?}",
            start.elapsed()
        );
    }

    /// A reply to an on-demand heartbeat counts as a sign of life. Here the
    /// remote takes 1.25 s to answer, longer than the 1 s interval, so the
    /// `beat` queued during the first heartbeat holds up the next scheduled
    /// one by a whole round trip. Its scheduled reply then comes 2.5 s after
    /// the previous scheduled one, past interval + tolerance, while the reply
    /// to `beat` arrived in between.
    #[tokio::test(start_paused = true)]
    async fn beat_reply_keeps_session() {
        let (mut hb, ctl, calls) =
            slow_pair(Duration::from_secs(1), Duration::from_secs(1), |_| {
                Duration::from_millis(1250)
            })
            .await;

        tokio::time::sleep(Duration::from_millis(500)).await;
        let (beat, res) = tokio::join!(
            ctl.beat(),
            tokio::time::timeout(Duration::from_secs(30), hb.accept_typed())
        );
        beat.expect("on-demand heartbeat");
        assert!(res.is_err(), "session should stay open");
        let calls = calls.lock().unwrap();
        assert!(calls.iter().all(Option::is_some), "{calls:?}");
    }

    /// A zero tolerance is raised to [MIN_TOLERANCE], so a reply that's a
    /// little slower than the one before doesn't close the session, whether
    /// the tolerance comes from the config or from `set_tolerance`.
    #[tokio::test(start_paused = true)]
    async fn zero_tolerance_allows_jitter() {
        let (mut hb, ctl, calls) = slow_pair(Duration::from_secs(1), Duration::ZERO, |n| {
            Duration::from_millis(if n % 2 == 0 { 0 } else { 200 })
        })
        .await;

        let res = tokio::time::timeout(Duration::from_secs(10), hb.accept_typed()).await;
        assert!(
            res.is_err(),
            "session should stay open with a zero tolerance"
        );
        ctl.set_tolerance(Duration::ZERO);
        let res = tokio::time::timeout(Duration::from_secs(10), hb.accept_typed()).await;
        assert!(
            res.is_err(),
            "session should stay open after set_tolerance(0)"
        );

        let calls = calls.lock().unwrap();
        assert!(calls.iter().all(Option::is_some), "{calls:?}");
        assert!(calls.len() >= 18, "{}", calls.len());
    }

    /// Lowering the interval long after the last heartbeat sends one
    /// heartbeat right away, not one for every new interval that has passed.
    #[tokio::test(start_paused = true)]
    async fn lowering_interval_late_doesnt_burst() {
        let (mut hb, ctl, calls) =
            healthy_pair(Duration::from_secs(60), Duration::from_secs(2)).await;

        tokio::time::sleep(Duration::from_secs(50)).await;
        assert_eq!(calls.lock().unwrap().len(), 1);
        ctl.set_interval(Duration::from_secs(1));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            calls.lock().unwrap().len(),
            2,
            "one heartbeat should follow the change at once"
        );

        let res = tokio::time::timeout(Duration::from_millis(5500), hb.accept_typed()).await;
        assert!(res.is_err(), "session should stay open");
        let calls = calls.lock().unwrap();
        assert!(calls.iter().all(Option::is_some), "{calls:?}");
        assert!((6..=8).contains(&calls.len()), "{}", calls.len());
    }

    /// Several interval changes before the next heartbeat don't push it past
    /// the deadline the check task is already waiting on.
    #[tokio::test(start_paused = true)]
    async fn consecutive_set_interval_keeps_session() {
        let (mut hb, ctl, calls) =
            healthy_pair(Duration::from_secs(1), Duration::from_secs(2)).await;

        tokio::time::sleep(Duration::from_millis(500)).await;
        ctl.set_interval(Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(100)).await;
        ctl.set_interval(Duration::from_secs(20));

        let res = tokio::time::timeout(Duration::from_secs(120), hb.accept_typed()).await;
        assert!(res.is_err(), "session should stay open");
        let calls = calls.lock().unwrap();
        assert!(calls.iter().all(Option::is_some), "{calls:?}");
    }

    /// An interval the requester never schedules doesn't set the check
    /// task's deadline. Here the check task sees a 1 s interval that the
    /// requester misses, because the interval changes again to 20 s before
    /// the requester looks. The requester keeps its beat 10 s out, so a
    /// deadline based on 1 s would report a healthy session as missed.
    #[tokio::test(start_paused = true)]
    async fn skipped_interval_doesnt_set_deadline() {
        let durations: Arc<std::sync::OnceLock<Arc<(AtomicU64, AtomicU64)>>> = Default::default();
        let calls: Calls = Default::default();
        let (d, c) = (durations.clone(), calls.clone());
        // On the first reply, store a 1 s interval without waking the
        // requester. That's the state between two set_interval calls
        // before the requester has run.
        let handler = move |lat: Option<Duration>| {
            let mut calls = c.lock().unwrap();
            if calls.is_empty() {
                d.get()
                    .unwrap()
                    .0
                    .store(Duration::from_secs(1).as_nanos() as u64, Ordering::Relaxed);
            }
            calls.push(lat);
            async { Ok::<(), Box<dyn StdError>>(()) }
        };

        let (left, right) = duplex(64 * 1024);
        let server = Typed::new(SessionBuilder::new(left).server().start());
        let (mut server, _server_ctl) = Heartbeat::start(server, config(None)).await.unwrap();
        tokio::spawn(async move { while server.accept_typed().await.is_ok() {} });

        let client = Typed::new(SessionBuilder::new(right).client().start());
        let cfg = HeartbeatConfig {
            interval: Duration::from_secs(10),
            tolerance: Duration::from_secs(2),
            handler: Some(Arc::new(handler)),
        };
        let (mut hb, ctl) = Heartbeat::start(client, cfg).await.unwrap();
        durations.set(ctl.durations.clone()).unwrap();

        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(calls.lock().unwrap().len(), 1);
        ctl.set_interval(Duration::from_secs(20));

        let res = tokio::time::timeout(Duration::from_secs(60), hb.accept_typed()).await;
        assert!(res.is_err(), "session should stay open");
        let calls = calls.lock().unwrap();
        assert!(calls.iter().all(Option::is_some), "{calls:?}");
    }

    /// A zero interval doesn't stop heartbeating.
    #[tokio::test(start_paused = true)]
    async fn zero_interval_keeps_heartbeating() {
        let (mut hb, ctl, calls) =
            healthy_pair(Duration::from_secs(1), Duration::from_secs(2)).await;

        tokio::time::sleep(Duration::from_millis(500)).await;
        ctl.set_interval(Duration::ZERO);
        let res = tokio::time::timeout(Duration::from_secs(1), hb.accept_typed()).await;
        assert!(res.is_err(), "session should stay open");
        ctl.beat().await.expect("the requester should still run");

        ctl.set_interval(Duration::from_secs(1));
        let res = tokio::time::timeout(Duration::from_secs(30), hb.accept_typed()).await;
        assert!(res.is_err(), "session should stay open");
        let calls = calls.lock().unwrap();
        assert!(calls.iter().all(Option::is_some), "{calls:?}");
    }

    /// A handler that returns an error neither closes the session nor
    /// stops heartbeats.
    #[tokio::test(start_paused = true)]
    async fn handler_error_keeps_session_open() {
        let (left, right) = duplex(64 * 1024);
        let server = Typed::new(SessionBuilder::new(left).server().start());
        let (mut server, _server_ctl) = Heartbeat::start(server, config(None)).await.unwrap();
        tokio::spawn(async move { while server.accept_typed().await.is_ok() {} });

        let calls: Calls = Default::default();
        let c = calls.clone();
        let handler = move |lat: Option<Duration>| {
            c.lock().unwrap().push(lat);
            async { Err::<(), Box<dyn StdError>>("boom".into()) }
        };
        let client = Typed::new(SessionBuilder::new(right).client().start());
        let (mut hb, _ctl) = Heartbeat::start(client, config(Some(Arc::new(handler))))
            .await
            .unwrap();

        let res = tokio::time::timeout(Duration::from_secs(10), hb.accept_typed()).await;
        assert!(res.is_err(), "session should stay open");
        let calls = calls.lock().unwrap();
        assert!(calls.len() >= 9, "heartbeats should continue: {calls:?}");
        assert!(calls.iter().all(Option::is_some), "{calls:?}");
    }

    /// The responder echoes each heartbeat whole even when it arrives in
    /// pieces, and stops when the remote ends the stream rather than echoing
    /// zeroes.
    #[tokio::test(start_paused = true)]
    async fn responder_echoes_whole_heartbeats_and_stops_at_eof() {
        let (left, right) = duplex(64 * 1024);
        let server = Typed::new(SessionBuilder::new(left).server().start());
        let (mut server_open, mut server_accept) = server.split_typed();
        // Hold the client's own heartbeat stream without answering it; the
        // long interval keeps that from closing the session.
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok(stream) = server_accept.accept_typed().await {
                held.push(stream);
            }
        });

        let client = Typed::new(SessionBuilder::new(right).client().start());
        let cfg = HeartbeatConfig {
            interval: Duration::from_secs(3600),
            tolerance: Duration::from_secs(3600),
            handler: None,
        };
        let (mut hb, _ctl) = Heartbeat::start(client, cfg).await.unwrap();
        tokio::spawn(async move { while hb.accept_typed().await.is_ok() {} });

        let mut stream = server_open.open_typed(HEARTBEAT_TYPE).await.unwrap();
        stream.write_all(&[1, 2]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
        stream.write_all(&[3, 4]).await.unwrap();
        let mut buf = [0u8; 4];
        tokio::time::timeout(Duration::from_secs(1), stream.read_exact(&mut buf))
            .await
            .expect("the responder should echo the heartbeat")
            .unwrap();
        assert_eq!(buf, [1, 2, 3, 4]);

        stream.shutdown().await.unwrap();
        let mut rest = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(1), stream.read_to_end(&mut rest)).await;
        assert!(rest.is_empty(), "the responder echoed after EOF: {rest:?}");
    }

    /// A heartbeat stream that fails, or a reply that doesn't match the
    /// request, closes the session without reporting a missed heartbeat.
    #[tokio::test(start_paused = true)]
    async fn heartbeat_stream_failure_closes_session() {
        for mismatch in [false, true] {
            let (left, right) = duplex(64 * 1024);
            let mut server = Typed::new(SessionBuilder::new(left).server().start());
            let server = tokio::spawn(async move {
                let mut held = Vec::new();
                while let Ok(mut stream) = server.accept_typed().await {
                    let mut buf = [0u8; 4];
                    if stream.read_exact(&mut buf).await.is_err() {
                        continue;
                    }
                    if mismatch {
                        buf[0] = !buf[0];
                        let _ = stream.write_all(&buf).await;
                        held.push(stream);
                    }
                    // Otherwise drop the stream without answering.
                }
            });

            let (handler, calls) = recorder();
            let client = Typed::new(SessionBuilder::new(right).client().start());
            let cfg = HeartbeatConfig {
                interval: Duration::from_secs(10),
                tolerance: Duration::from_secs(10),
                handler: Some(handler),
            };
            let (mut hb, _ctl) = Heartbeat::start(client, cfg).await.unwrap();

            // Well before the heartbeat timeout.
            let res = tokio::time::timeout(Duration::from_secs(1), hb.accept_typed())
                .await
                .unwrap_or_else(|_| panic!("mismatch={mismatch}: accept should fail"));
            assert!(matches!(res, Err(Error::SessionClosed)));
            tokio::time::timeout(Duration::from_secs(1), server)
                .await
                .unwrap_or_else(|_| panic!("mismatch={mismatch}: remote should see the close"))
                .unwrap();

            tokio::time::sleep(Duration::from_secs(60)).await;
            let calls = calls.lock().unwrap();
            assert!(calls.is_empty(), "mismatch={mismatch}: {calls:?}");
        }
    }

    /// Once a heartbeat is missed, a handler that takes a while over the
    /// `None` call runs to completion even if the heartbeat is torn down in
    /// the meantime, as happens when the owner reconnects.
    #[tokio::test(start_paused = true)]
    async fn slow_handler_survives_teardown() {
        let (left, right) = duplex(64 * 1024);
        let mut server = Typed::new(SessionBuilder::new(left).server().start());
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok(stream) = server.accept_typed().await {
                held.push(stream);
            }
        });

        let finished = Arc::new(Mutex::new(Vec::new()));
        let f = finished.clone();
        let handler = move |lat: Option<Duration>| {
            let f = f.clone();
            async move {
                if lat.is_none() {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
                f.lock().unwrap().push(lat);
                Ok::<(), Box<dyn StdError>>(())
            }
        };
        let client = Typed::new(SessionBuilder::new(right).client().start());
        let (mut hb, ctl) = Heartbeat::start(client, config(Some(Arc::new(handler))))
            .await
            .unwrap();

        let res = tokio::time::timeout(Duration::from_secs(60), hb.accept_typed())
            .await
            .expect("accept should fail after a missed heartbeat");
        assert!(matches!(res, Err(Error::SessionClosed)));
        drop(ctl);
        drop(hb);

        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(*finished.lock().unwrap(), vec![None]);
    }

    /// An open that is waiting on the wrapped session when a heartbeat is
    /// missed fails rather than hanging.
    #[tokio::test(start_paused = true)]
    async fn pending_open_fails_after_missed_heartbeat() {
        // A session whose opens never finish and that can't be shut down.
        struct Stuck(Typed<crate::MuxadoSession>);
        #[async_trait]
        impl TypedAccept for Stuck {
            async fn accept_typed(&mut self) -> Result<TypedStream, Error> {
                self.0.accept_typed().await
            }
        }
        #[async_trait]
        impl TypedOpenClose for Stuck {
            async fn open_typed(&mut self, typ: StreamType) -> Result<TypedStream, Error> {
                if typ == HEARTBEAT_TYPE {
                    self.0.open_typed(typ).await
                } else {
                    future::pending().await
                }
            }
            async fn close(&mut self, error: Error, msg: String) -> Result<(), Error> {
                self.0.close(error, msg).await
            }
        }
        impl TypedSession for Stuck {
            type TypedAccept = Self;
            type TypedOpen = Self;
            fn split_typed(self) -> (Self, Self) {
                unimplemented!()
            }
        }

        let (left, right) = duplex(64 * 1024);
        let mut server = Typed::new(SessionBuilder::new(left).server().start());
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok(stream) = server.accept_typed().await {
                held.push(stream);
            }
        });

        let client = Stuck(Typed::new(SessionBuilder::new(right).client().start()));
        let (mut hb, _ctl) = Heartbeat::start(client, config(None)).await.unwrap();
        let res =
            tokio::time::timeout(Duration::from_secs(60), hb.open_typed(StreamType::clamp(1)))
                .await
                .expect("open should not hang after a missed heartbeat");
        assert!(matches!(res, Err(Error::SessionClosed)));
    }
}
