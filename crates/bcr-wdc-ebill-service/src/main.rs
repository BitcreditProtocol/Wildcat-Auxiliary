// ----- standard library imports
use bcr_common::{client::admin::notification::Client as NotificationClient, core::NodeId};
use bcr_ebill_api::{CourtConfig, DevModeConfig, MintConfig, NostrConfig, PaymentConfig};
use bcr_ebill_core::protocol::{
    OptionalPostalAddress, Timestamp, blockchain::identity::IdentityType, crypto::BcrKeys,
};
use std::sync::Arc;
use std::{env, str::FromStr};
use tokio::sync::oneshot;
// ----- extra library imports
use bcr_ebill_api::{
    external::mint::MintClient, service::transport_service::restore::RestoreAccountApi,
};
use bcr_ebill_transport::{
    PushService, create_nostr_clients, create_nostr_consumer, create_restore_account_service,
};
use sqlx::{Connection, PgConnection};
use std::fs;
use std::path::Path;
use tokio::signal;
use tracing::{info, warn};
use tracing_subscriber::{
    filter::{LevelFilter, Targets},
    prelude::*,
};

// ----- local modules
mod job;
// ----- end imports

const ENS_CLIENT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Debug, Clone, serde::Deserialize)]
struct MainConfig {
    bind_address: std::net::SocketAddr,
    appcfg: bcr_wdc_ebill_service::AppConfig,
    log_level: String,
    /// Restore an existing account into a fresh database before starting the normal runtime
    #[serde(default)]
    restore: bool,
}

#[derive(Debug, serde::Deserialize)]
struct SeedConfig {
    mnemonic: bip39::Mnemonic,
}

#[tokio::main]
async fn main() {
    let cfg_path = env::var("EBILL_CONFIG_FILE").unwrap_or_else(|_| "config.toml".to_string());
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("failed to install default provider for rustls ring");
    // parse and create config
    let settings = config::Config::builder()
        .add_source(config::File::with_name(&cfg_path))
        .add_source(
            config::Environment::with_prefix("EBILL")
                .separator("__")
                .list_separator(",")
                .with_list_parse_key("appcfg.nostr_cfg.relays")
                .with_list_parse_key("appcfg.nostr_cfg.blossom_servers")
                .try_parsing(true),
        )
        .build()
        .expect("Failed to build ebill config");

    let maincfg: MainConfig = settings
        .try_deserialize()
        .expect("Failed to parse ebill config");

    assert!(
        !maincfg.restore || !maincfg.appcfg.create_identity_if_none_exists,
        "Restore mode requires create_identity_if_none_exists=false"
    );
    assert!(
        maincfg.appcfg.recent_dm_catchup_interval_seconds > 0,
        "recent_dm_catchup_interval_seconds must be greater than zero"
    );

    ensure_temp_dir(&maincfg.appcfg.ebill_db.temp_files_path)
        .expect("couldn't create temp files dir");

    // seed is acquired from environment variables
    let settings = config::Config::builder()
        .add_source(config::Environment::with_prefix("EBILL"))
        .build()
        .expect("Failed to build seed config");

    let seedcfg: SeedConfig = settings
        .try_deserialize()
        .expect("Failed to parse seed config");
    let keys_from_mnemonic = BcrKeys::from_seedphrase(&seedcfg.mnemonic.to_string())
        .expect("Failed to build keys from seed phrase");

    tracing_log::LogTracer::init().expect("LogTracer init");
    let level_filter = LevelFilter::from_str(&maincfg.log_level).expect("log level");
    let targets = Targets::new()
        .with_default(LevelFilter::INFO)
        .with_target("nostr_relay_pool", LevelFilter::INFO)
        .with_target("bcr_ebill_api", level_filter)
        .with_target("bcr_ebill_core", level_filter)
        .with_target("bcr_ebill_transport", level_filter)
        .with_target("bcr_ebill_persistence", level_filter)
        .with_target("bcr_wdc_ebill_service", level_filter)
        .with_target("bcr_common", level_filter);
    let stdout_log = tracing_subscriber::fmt::layer()
        .with_filter(level_filter)
        .with_filter(targets);
    let subscriber = tracing_subscriber::registry().with(stdout_log);
    tracing::subscriber::set_global_default(subscriber)
        .expect("tracing::subscriber::set_global_default");

    // create bcr_ebill_api config
    let api_config = Arc::new(bcr_ebill_api::Config {
        court_config: CourtConfig {
            default_url: maincfg.appcfg.court_config.default_url.clone(),
        },
        dev_mode_config: DevModeConfig {
            on: maincfg.appcfg.dev_mode_config.on,
            mandatory_email_confirmations: maincfg
                .appcfg
                .dev_mode_config
                .mandatory_email_confirmations,
        },
        bitcoin_network: maincfg.appcfg.bitcoin_network.clone(),
        esplora_base_urls: vec![maincfg.appcfg.esplora_base_url.clone()],
        nostr_config: NostrConfig {
            relays: maincfg.appcfg.nostr_cfg.relays.clone(),
            blossom_servers: maincfg.appcfg.nostr_cfg.blossom_servers.clone(),
            max_relays: Some(50),
            relay_ack_threshold: 1,
        },
        mint_config: MintConfig {
            default_mint_url: maincfg.appcfg.mint_config.default_mint_url.clone(),
            default_mint_node_id: NodeId::from_str(
                &maincfg.appcfg.mint_config.default_mint_node_id,
            )
            .expect("Invalid Mint Node Id"),
        },
        db_conf: bcr_ebill_persistence::DbConfig {
            connection_string: maincfg.appcfg.ebill_db.pg_connection.clone(),
            temp_files_path: maincfg.appcfg.ebill_db.temp_files_path.clone(),
        },
        payment_config: PaymentConfig {
            num_confirmations_for_payment: maincfg
                .appcfg
                .payment_config
                .num_confirmations_for_payment,
        },
    });

    // make sure we have a fresh DB if we're restoring
    if maincfg.restore {
        info!("Checking fresh database for account restoration");
        ensure_fresh_restore_database(&api_config.db_conf.connection_string).await;
    }

    // initialize DB context
    let db = bcr_ebill_api::get_db_context(api_config.clone(), &keys_from_mnemonic)
        .await
        .expect("Failed to create DB context");
    // set the network and check if the configured network matches the persisted network and fail, if not
    db.identity_store
        .set_or_check_network(api_config.bitcoin_network())
        .await
        .expect("Couldn't set, or check btc network");

    // initialize identity keys from mnemonic, if they're not set
    let keys = db
        .identity_store
        .get_or_create_key_pair(&keys_from_mnemonic, &seedcfg.mnemonic.to_string())
        .await
        .expect("Could not initialize or validate identity keys");

    if keys != keys_from_mnemonic {
        panic!("Keys from mnemonic don't match keys in the database");
    }

    let local_node_id = NodeId::new(keys.pub_key(), api_config.bitcoin_network());
    info!("Local node id: {local_node_id}");
    info!("Local npub as hex: {:?}", local_node_id.npub().to_hex());

    // restore the identity for the given mnemonic
    if maincfg.restore {
        info!("Starting account restoration");

        let recovery_service = create_restore_account_service(
            api_config.clone(),
            &keys,
            Arc::new(PushService::new()),
            Arc::new(MintClient::new(api_config.clone())),
        )
        .await
        .expect("Failed to create account restoration service");

        recovery_service
            .restore_account()
            .await
            .expect("Account restoration failed");

        drop(recovery_service);

        match db.identity_store.get().await {
            Ok(_) => {
                info!("Restoration finished; identity recovered");
            }
            Err(bcr_ebill_persistence::Error::NoSuchEntity(_, _)) => {
                warn!(
                    "Restoration finished without an available identity. Background recovery will continue"
                );
            }
            Err(e) => {
                panic!("Could not read identity after restoration: {e}");
            }
        }
        info!("Starting normal runtime. Disable restore mode before the next service restart");
    }

    // set up nostr clients for existing identities
    let nostr_client = create_nostr_clients(
        api_config.clone(),
        db.identity_store.clone(),
        db.company_store.clone(),
        db.nostr_contact_store.clone(),
    )
    .await
    .expect("Failed to create nostr clients");

    let db_clone = db.clone();
    // set up application context
    let app =
        bcr_wdc_ebill_service::AppController::new(api_config.clone(), nostr_client.clone(), db)
            .await;

    // before creating the identity, or running jobs, we need to make sure we're connected to a relay
    app.notification_service.connect().await;
    // wait a few seconds to make sure we're connected
    tokio::time::sleep(std::time::Duration::from_secs(5)).await;

    // create identity if we don't restore and it doesn't exist and the flag for initializing a default identity is set
    // this is only useful, if we start an identity from scratch, otherwise we want to just recover a seed
    if !maincfg.restore
        && maincfg.appcfg.create_identity_if_none_exists
        && !app.identity_service.identity_exists().await
    {
        info!("No identity found - creating from config");
        app.identity_service
            .create_identity(
                IdentityType::Ident,
                maincfg.appcfg.identity_config.name.clone(),
                Some(maincfg.appcfg.identity_config.email.clone()),
                OptionalPostalAddress {
                    country: Some(maincfg.appcfg.identity_config.country.clone()),
                    city: Some(maincfg.appcfg.identity_config.city.clone()),
                    zip: Some(maincfg.appcfg.identity_config.zip.clone()),
                    address: Some(maincfg.appcfg.identity_config.address.clone()),
                },
                None,
                None,
                None,
                None,
                None,
                None,
                Timestamp::now(),
            )
            .await
            .expect("Failed to create identity");
    }

    let router = bcr_wdc_ebill_service::routes(app.clone());

    let notification_client = match maincfg.appcfg.ens_url.clone() {
        Some(ens_url) => Some(NotificationClient::new(ens_url, ENS_CLIENT_TIMEOUT)),
        None => {
            warn!("No ens_url configured - admin notifications are disabled");
            None
        }
    };

    // run jobs in background
    let app_clone = app.clone();
    let job_handle = tokio::spawn(async move {
        job::run(
            app_clone.clone(),
            notification_client,
            maincfg.appcfg.job_runner_initial_delay_seconds,
            maincfg.appcfg.job_runner_check_interval_seconds,
        )
        .await
    });

    // set up nostr event consumer
    let nostr_consumer = create_nostr_consumer(
        nostr_client.clone(),
        app.contact_service.clone(),
        app.push_service.clone(),
        app.chain_key_service.clone(),
        db_clone.clone(),
        app.mint_client.clone(),
        api_config.clone(),
    )
    .await
    .expect("Failed to create Nostr consumer");

    let recent_dm_catchup_interval =
        std::time::Duration::from_secs(maincfg.appcfg.recent_dm_catchup_interval_seconds);
    let (nostr_shutdown_tx, mut nostr_shutdown_rx) = oneshot::channel::<()>();
    let nostr_handle = tokio::spawn(async move {
        info!("Starting Nostr consumer supervisor");

        loop {
            let result = tokio::select! {
                biased;
                _ = &mut nostr_shutdown_rx => break,
                result = nostr_consumer.start() => result,
            };

            match result {
                Ok(mut tasks) => {
                    tasks.spawn(job::run_recent_dm_catchup(
                        recent_dm_catchup_interval,
                        nostr_consumer.clone(),
                    ));
                    info!("Nostr consumer started with {} tasks", tasks.len());
                    let shutting_down = tokio::select! {
                        biased;
                        _ = &mut nostr_shutdown_rx => true,
                        result = tasks.join_next() => {
                            warn!(
                                "Nostr consumer task exited unexpected: {result:?}"
                            );
                            false
                        }
                    };
                    // Abort and join the remaining consumer tasks
                    tasks.shutdown().await;
                    if shutting_down {
                        break;
                    }
                }
                Err(e) => {
                    warn!("Failed to start Nostr consumer: {e}");
                }
            }

            // wait a bit before restart to avoid a quick restart loop
            tokio::select! {
                biased;
                _ = &mut nostr_shutdown_rx => break,
                _ = tokio::time::sleep(
                    std::time::Duration::from_secs(2),
                ) => {}
            }
            info!("Restarting Nostr consumer after failure");
        }
        info!("Nostr consumer supervisor stopped");
    });

    // run web server
    let listener = tokio::net::TcpListener::bind(&maincfg.bind_address)
        .await
        .expect("Failed to bind to address");

    // remove sensitive fields from config to log it at startup
    let mut config_to_log = maincfg.clone();
    config_to_log.appcfg.ebill_db.pg_connection = "PG_CONN_STRING".to_string();

    info!(
        "E-Bill Service running at http://{} with config: {:?}",
        &maincfg.bind_address, &config_to_log
    );
    let server_result = axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await;
    info!("Stopping background workers");
    job_handle.abort();
    let _ = job_handle.await;
    let _ = nostr_shutdown_tx.send(());
    if let Err(e) = nostr_handle.await {
        warn!("Nostr consumer supervisor exited with error: {e}");
    }
    app.notification_service.stop_propagation_retries();
    info!("Background worker shutdown requested");
    server_result.expect("Failed to run server");
}

fn ensure_temp_dir(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(Path::new(path))
}

// makes sure the database is empty for restoration
async fn ensure_fresh_restore_database(connection_string: &str) {
    let mut connection = PgConnection::connect(connection_string)
        .await
        .expect("Could not connect to restoration database");
    let has_tables: bool = sqlx::query_scalar(
        r#"
        SELECT EXISTS (
            SELECT 1
            FROM pg_catalog.pg_class AS c
            JOIN pg_catalog.pg_namespace AS n
                ON n.oid = c.relnamespace
            WHERE n.nspname <> 'information_schema'
              AND n.nspname !~ '^pg_'
              AND c.relkind IN ('r', 'p', 'f', 'm')
        )
        "#,
    )
    .fetch_one(&mut connection)
    .await
    .expect("Could not inspect restoration database");
    assert!(
        !has_tables,
        "Restore requires a fresh PostgreSQL database without existing application tables"
    );
    connection
        .close()
        .await
        .expect("Could not close restoration database connection");
}

async fn shutdown_signal() {
    let ctrl_c = async {
        signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("failed to install signal handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
