use std::collections::BTreeMap;
use std::sync::Arc;

use ownpg_core::config::{AppPaths, Environment, FlagLayer, Settings, Sources, resolve};
use ownpg_core::server::stdio_front::StdioFront;
use ownpg_core::server::{Server, stdio};
use rmcp::service::{RunningService, Service};
use rmcp::{ClientLifecycleMode, ClientServiceExt, RoleClient};
use tokio_postgres::NoTls;

pub(crate) const DSN_VARIABLE: &str = "OWNPG_TEST_DSN";
pub(crate) const PGBOUNCER_DSN_VARIABLE: &str = "OWNPG_TEST_PGBOUNCER_DSN";
const AUTOVACUUM_RETRIES: u32 = 50;

pub(crate) fn requires_tcp_host(host: &str) -> bool {
    if host.starts_with('/') {
        eprintln!(
            "the {DSN_VARIABLE} host is a Unix socket path; the SSH tunnel tests are skipped"
        );
        return false;
    }
    true
}

pub(crate) fn pgbouncer_admin_dsn() -> Option<String> {
    std::env::var(PGBOUNCER_DSN_VARIABLE)
        .ok()
        .filter(|text| !text.trim().is_empty())
}

pub(crate) struct Scratch {
    pub(crate) maintenance_dsn: String,
    pub(crate) database: String,
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) user: String,
    _dir: tempfile::TempDir,
    pub(crate) paths: AppPaths,
    clean_up: std::sync::Mutex<Vec<String>>,
}

pub(crate) fn maintenance_dsn() -> Option<String> {
    std::env::var(DSN_VARIABLE)
        .ok()
        .filter(|text| !text.trim().is_empty())
}

pub(crate) async fn scratch() -> Option<Scratch> {
    let Some(maintenance_dsn) = maintenance_dsn() else {
        eprintln!("{DSN_VARIABLE} is not set; the live database tests are skipped");
        return None;
    };
    let config: tokio_postgres::Config = maintenance_dsn
        .parse()
        .expect("OWNPG_TEST_DSN is a libpq connection string");
    let host = match config.get_hosts().first() {
        Some(tokio_postgres::config::Host::Tcp(host)) => host.clone(),
        #[cfg(unix)]
        Some(tokio_postgres::config::Host::Unix(path)) => path.display().to_string(),
        None => "127.0.0.1".to_owned(),
    };
    let port = config.get_ports().first().copied().unwrap_or(5432);
    let user = config.get_user().unwrap_or("postgres").to_owned();
    static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let sequence = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let database = format!("ownpg_test_{}_{sequence}", std::process::id());
    let (client, connection) = config
        .connect(NoTls)
        .await
        .expect("the maintenance database answers");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let provider = if major_of(&client).await >= 15 {
        " LOCALE_PROVIDER = 'libc'"
    } else {
        ""
    };
    let statement = format!(
        "CREATE DATABASE {database} WITH OWNER = {user} TEMPLATE = template0 ENCODING = 'UTF8'{provider} LOCALE = 'en_US.UTF-8' CONNECTION LIMIT = -1"
    );
    client
        .batch_execute(&statement)
        .await
        .expect("the scratch database is created");
    let directory = tempfile::tempdir().expect("a temporary home for the test");
    let paths = AppPaths::from_base(
        directory.path().join("config"),
        directory.path().join("data"),
    );
    Some(Scratch {
        maintenance_dsn,
        database,
        host,
        port,
        user,
        _dir: directory,
        paths,
        clean_up: std::sync::Mutex::new(Vec::new()),
    })
}

pub(crate) async fn major_of(client: &tokio_postgres::Client) -> i32 {
    client
        .query_one(
            "SELECT current_setting('server_version_num')::int / 10000",
            &[],
        )
        .await
        .expect("the server names its version")
        .get(0)
}

impl Scratch {
    pub(crate) async fn major(&self) -> i32 {
        major_of(&self.client().await).await
    }

    pub(crate) fn other_database(&self, ending: &str) -> String {
        let name = format!("{}_{ending}", self.database);
        self.at_the_end(format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"));
        name
    }

    pub(crate) fn at_the_end(&self, statement: String) {
        self.clean_up.lock().unwrap().push(statement);
    }

    pub(crate) async fn client_of(&self, database: &str) -> tokio_postgres::Client {
        let mut config: tokio_postgres::Config = self
            .maintenance_dsn
            .parse()
            .expect("OWNPG_TEST_DSN is a libpq connection string");
        config.dbname(database);
        let (client, connection) = config.connect(NoTls).await.expect("the database answers");
        tokio::spawn(async move {
            let _ = connection.await;
        });
        client
    }

    pub(crate) fn environment(&self) -> Environment {
        let mut vars = BTreeMap::new();
        vars.insert("OWNPG_DATABASE".to_owned(), self.database.clone());
        vars.insert("OWNPG_HOST".to_owned(), self.host.clone());
        vars.insert("OWNPG_PORT".to_owned(), self.port.to_string());
        vars.insert("OWNPG_USER".to_owned(), self.user.clone());
        Environment::new(vars, None, Some(self.user.clone()))
    }

    pub(crate) fn settings(&self, flag_layer: FlagLayer) -> Settings {
        let env = self.environment();
        resolve(
            flag_layer,
            Sources {
                env: &env,
                paths: self.paths.clone(),
                keychain: None,
            },
        )
        .expect("the scratch settings resolve")
        .0
    }

    pub(crate) fn settings_with(
        &self,
        flag_layer: FlagLayer,
        environment_pairs: &[(&str, &str)],
    ) -> Settings {
        let mut env = self.environment();
        for (name, env_value) in environment_pairs {
            env = env.with_var(name, env_value);
        }
        resolve(
            flag_layer,
            Sources {
                env: &env,
                paths: self.paths.clone(),
                keychain: None,
            },
        )
        .expect("the scratch settings resolve")
        .0
    }

    pub(crate) async fn client(&self) -> tokio_postgres::Client {
        let mut config: tokio_postgres::Config = self
            .maintenance_dsn
            .parse()
            .expect("OWNPG_TEST_DSN is a libpq connection string");
        config.dbname(&self.database);
        let (client, connection) = config
            .connect(NoTls)
            .await
            .expect("the scratch database answers");
        tokio::spawn(async move {
            let _ = connection.await;
        });
        client
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let dsn = self.maintenance_dsn.clone();
        let database = self.database.clone();
        let mut databases = std::mem::take(&mut *self.clean_up.lock().unwrap());
        databases.reverse();
        let (databases, rest): (Vec<String>, Vec<String>) = databases
            .into_iter()
            .partition(|statement| statement.starts_with("DROP DATABASE"));
        let cleanup = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime for the scratch cleanup");
            runtime.block_on(async move {
                let config: tokio_postgres::Config =
                    dsn.parse().expect("a libpq connection string");
                let (client, connection) = config
                    .connect(NoTls)
                    .await
                    .expect("the maintenance database answers the cleanup");
                tokio::spawn(async move {
                    let _ = connection.await;
                });
                let own = format!("DROP DATABASE IF EXISTS {database} WITH (FORCE)");
                let mut failed_statements = Vec::new();
                for statement in databases.into_iter().chain([own]).chain(rest) {
                    let mut done = client.batch_execute(&statement).await;
                    for _ in 0..AUTOVACUUM_RETRIES {
                        if done.is_ok() || !statement.starts_with("DROP DATABASE") {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                        done = client.batch_execute(&statement).await;
                    }
                    if let Err(error) = done {
                        failed_statements.push(format!("`{statement}`: {error:?}"));
                    }
                }
                assert!(
                    failed_statements.is_empty(),
                    "left behind: {failed_statements:#?}"
                );
            });
        });
        let cleaned = cleanup.join();
        assert!(
            cleaned.is_ok() || std::thread::panicking(),
            "the test left something behind on the server"
        );
    }
}

pub(crate) async fn connect_stdio<C>(
    server: Arc<Server>,
    handler: C,
    lifecycle: ClientLifecycleMode,
) -> (
    RunningService<RoleClient, C>,
    tokio::task::JoinHandle<ownpg_core::Result<ownpg_core::ExitClass>>,
)
where
    C: Service<RoleClient>,
{
    let (client_side, server_side) = tokio::io::duplex(1 << 20);
    let (server_read, server_write) = tokio::io::split(server_side);
    let server_task = tokio::spawn(stdio::serve(
        Arc::new(StdioFront::of(server)),
        server_read,
        server_write,
    ));
    let (client_read, client_write) = tokio::io::split(client_side);
    let client = handler
        .serve_with_lifecycle((client_read, client_write), lifecycle)
        .await
        .expect("the client handshake completes");
    (client, server_task)
}

pub(crate) fn shared(settings: Settings) -> Arc<Settings> {
    Arc::new(settings)
}
