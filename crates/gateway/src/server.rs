//! `serve`: wires the API, the workers and graceful shutdown.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use modem::SmsModem;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::api::dev::DevModem;
use crate::api::{self, AppState};
use crate::config::{Config, ModemKind};
use crate::modem_ctl::{ModemHandle, PauseState};
use crate::phone::NumberPolicy;
use crate::supervisor::Tasks;
use crate::webhooks::Dispatcher;
use crate::workers::inbound::InboundPoller;
use crate::workers::outbound::OutboundWorker;
use crate::{db, http_server, metrics, workers};

pub async fn serve(config: Config) -> anyhow::Result<()> {
    let prometheus = metrics::install()?;
    let pool = db::connect(&config.database).await?;
    if config.database.migrate_on_start {
        db::migrate(&pool).await?;
    }
    workers::inbound::check_routing(&pool, &config.inbound).await;

    let modem_config = config
        .modem
        .clone()
        .context("missing [modem] configuration section")?;
    let (modem, dev): (Arc<dyn SmsModem>, Option<Arc<DevModem>>) = match modem_config.kind {
        ModemKind::Mock => {
            tracing::warn!("using the mock modem: no SMS will actually be sent");
            let dev = Arc::new(DevModem::new(modem_config.timezone()));
            (dev.clone(), Some(dev))
        }
        ModemKind::Tplink => {
            let tplink = modem_config.tplink.clone().expect("validated at load");
            tracing::info!(url = %tplink.url, "using the TP-Link modem");
            let modem = modem::tplink::TplinkModem::new(tplink)
                .context("cannot initialize the TP-Link modem")?;
            (Arc::new(modem), None)
        }
    };

    let pause: PauseState = db::get_setting(&pool, api::modem::PAUSE_SETTING)
        .await?
        .unwrap_or_default();
    if pause.active(chrono::Utc::now()) {
        tracing::warn!(until = ?pause.until, "modem paused (persisted state)");
    }
    let modem = Arc::new(ModemHandle::new(
        modem,
        pause,
        Duration::from_secs(modem_config.op_timeout_secs),
    ));

    let config = Arc::new(config);
    let policy = Arc::new(NumberPolicy::new(&config.validation));
    tracing::info!(destinations = %policy, "outbound destination policy");
    let outbound_wake = Arc::new(Notify::new());
    let webhook_wake = Arc::new(Notify::new());
    let shutdown = CancellationToken::new();
    let dispatcher = Dispatcher::new(pool.clone(), config.webhooks.clone(), webhook_wake.clone())?;

    // Finish binding before starting anything that can claim or send an SMS.
    let metrics_listener = if let Some(addr) = config.metrics.listen {
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .with_context(|| format!("cannot listen on {addr}"))?;
        Some((addr, listener))
    } else {
        None
    };
    let addr = config.server.listen;
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("cannot listen on {addr}"))?;

    let mut tasks = Tasks::new();

    tasks.spawn(
        "outbound worker",
        OutboundWorker {
            pool: pool.clone(),
            modem: modem.clone(),
            config: config.outbound.clone(),
            wake: outbound_wake.clone(),
            webhook_wake: webhook_wake.clone(),
        }
        .run(shutdown.clone()),
    );
    tasks.spawn(
        "inbound poller",
        InboundPoller {
            pool: pool.clone(),
            modem: modem.clone(),
            config: config.inbound.clone(),
            timezone: modem_config.timezone(),
            policy: policy.clone(),
            webhook_wake: webhook_wake.clone(),
        }
        .run(shutdown.clone()),
    );
    tasks.spawn("webhook dispatcher", dispatcher.run(shutdown.clone()));
    tasks.spawn(
        "status refresher",
        workers::status_refresher(
            modem.clone(),
            Duration::from_secs(modem_config.status_interval_secs.max(5)),
            shutdown.clone(),
        ),
    );
    tasks.spawn(
        "stats",
        workers::stats(pool.clone(), prometheus.clone(), shutdown.clone()),
    );
    tasks.spawn(
        "retention job",
        workers::retention(pool.clone(), config.retention.clone(), shutdown.clone()),
    );

    let state = AppState {
        pool: pool.clone(),
        config: config.clone(),
        modem: modem.clone(),
        modem_kind: modem_config.kind,
        policy,
        dev,
        metrics: prometheus,
        outbound_wake,
    };

    let header_timeout = Duration::from_secs(config.server.header_timeout_secs);
    if let Some((addr, metrics_listener)) = metrics_listener {
        tracing::info!(%addr, "metrics listening");
        let router = api::metrics_router(state.clone());
        tasks.spawn(
            "metrics server",
            http_server::serve(metrics_listener, router, header_timeout, shutdown.clone()),
        );
    }
    tracing::info!(%addr, "API listening");
    let router = api::router(state, config.metrics.listen.is_none());
    tasks.spawn(
        "API server",
        http_server::serve(listener, router, header_timeout, shutdown.clone()),
    );

    // Runs until a signal, or until a task stops on its own: a failure.
    let grace = Duration::from_secs(config.server.shutdown_timeout_secs);
    let result = tasks.supervise(shutdown_signal(), &shutdown, grace).await;
    modem.shutdown().await;
    pool.close().await;
    tracing::info!("stopped");
    result
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = term => {}
    }
}
