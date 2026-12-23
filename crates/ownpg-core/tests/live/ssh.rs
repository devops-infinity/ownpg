use crate::support;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use ownpg_core::ErrorId;
use ownpg_core::config::profile::{ProfileEntry, ProfileFile, SshEntry};
use ownpg_core::config::{Environment, FlagLayer, Sources, resolve};
use ownpg_core::connect::ssh::Hints;
use ownpg_core::connect::{Connector, Via};
use ownpg_core::shape::Cell;
use russh::keys::known_hosts::learn_known_hosts_path;
use russh::keys::{PrivateKey, PublicKey};
use russh::server::{self, Auth, Msg, Session};
use russh::{Channel, ChannelId};
use tokio::net::TcpListener;

struct Bastion {
    accepted_key: PublicKey,
    user: String,
}

impl server::Handler for Bastion {
    type Error = russh::Error;

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: server::VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        if user == self.user && *key.public_key == self.accepted_key {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host_to_connect: &str,
        port_to_connect: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: server::ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        let target = format!("{host_to_connect}:{port_to_connect}");
        match tokio::net::TcpStream::connect(&target).await {
            Ok(mut upstream) => {
                reply.accept().await;
                tokio::spawn(async move {
                    let mut stream = channel.into_stream();
                    let _ = tokio::io::copy_bidirectional(&mut stream, &mut upstream).await;
                });
            }
            Err(_) => {
                reply.reject(russh::ChannelOpenFailure::ConnectFailed).await;
            }
        }
        Ok(())
    }

    async fn channel_close(
        &mut self,
        _channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        Ok(())
    }
}

struct RunningBastion {
    port: u16,
    host_key: PublicKey,
    _task: tokio::task::JoinHandle<()>,
}

async fn start_bastion(client_key: PublicKey) -> RunningBastion {
    let host_key = PrivateKey::random(&mut rand::rng(), ssh_key::Algorithm::Ed25519).unwrap();
    let host_public_key = host_key.public_key().clone();
    let mut config = server::Config::default();
    config.keys = vec![host_key];
    config.auth_rejection_time = std::time::Duration::from_millis(10);
    let config = Arc::new(config);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let handler = Bastion {
                accepted_key: client_key.clone(),
                user: "deploy".to_owned(),
            };
            let config = Arc::clone(&config);
            tokio::spawn(async move {
                if let Ok(session) = server::run_stream(config, stream, handler).await {
                    let _ = session.await;
                }
            });
        }
    });
    RunningBastion {
        port,
        host_key: host_public_key,
        _task: task,
    }
}

struct ClientKey {
    path: PathBuf,
    public: PublicKey,
}

fn write_client_key(directory: &std::path::Path) -> ClientKey {
    write_named_client_key(directory, "id_ed25519")
}

fn write_named_client_key(directory: &std::path::Path, name: &str) -> ClientKey {
    let key = PrivateKey::random(&mut rand::rng(), ssh_key::Algorithm::Ed25519).unwrap();
    let path = directory.join(name);
    let encoded = key.to_openssh(ssh_key::LineEnding::LF).unwrap();
    std::fs::write(&path, encoded.as_bytes()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    ClientKey {
        path,
        public: key.public_key().clone(),
    }
}

fn tunnel_settings(
    scratch: &support::Scratch,
    ssh: SshEntry,
    trust_new_host: Option<bool>,
) -> ownpg_core::config::Settings {
    let mut file = ProfileFile::default();
    file.profiles.insert(
        "tunnel".to_owned(),
        ProfileEntry {
            database: Some(scratch.database.clone()),
            host: Some(scratch.host.clone()),
            port: Some(scratch.port),
            user: Some(scratch.user.clone()),
            ssh: Some(ssh),
            ..ProfileEntry::default()
        },
    );
    file.save(&scratch.paths.config_file).unwrap();
    let env = Environment::new(BTreeMap::new(), None, Some("tester".to_owned()));
    resolve(
        FlagLayer {
            profile: Some("tunnel".to_owned()),
            ssh_trust_new_host: trust_new_host,
            ..FlagLayer::default()
        },
        Sources {
            env: &env,
            paths: scratch.paths.clone(),
            keychain: None,
        },
    )
    .unwrap()
    .0
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tunnel_through_an_in_process_bastion_reaches_postgresql() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    if scratch.host.starts_with('/') {
        eprintln!("the maintenance DSN uses a socket; the tunnel test needs a TCP host");
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let client_key = write_client_key(directory.path());
    let bastion = start_bastion(client_key.public.clone()).await;
    let known_hosts = directory.path().join("known_hosts");
    learn_known_hosts_path("127.0.0.1", bastion.port, &bastion.host_key, &known_hosts).unwrap();
    let settings = tunnel_settings(
        &scratch,
        SshEntry {
            host: "127.0.0.1".to_owned(),
            port: Some(bastion.port),
            user: Some("deploy".to_owned()),
            key_file: Some(client_key.path.clone()),
            agent: Some(false),
            known_hosts: Some(known_hosts),
            ..SshEntry::default()
        },
        None,
    );
    let connector = Connector::new(Arc::new(settings)).with_ssh_hints(Hints::default());
    let session = connector.connect().await.expect("the tunnel connects");
    assert_eq!(session.details.via, Via::Ssh);
    assert!(
        session.details.target.contains("via deploy@127.0.0.1"),
        "{}",
        session.details.target
    );
    let one: i32 = session
        .client
        .query_one("SELECT 1", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(one, 1);
    assert_eq!(session.details.database, scratch.database);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_host_key_is_recorded_on_first_use_and_a_changed_one_is_refused() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    if !support::requires_tcp_host(&scratch.host) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let client_key = write_client_key(directory.path());
    let bastion = start_bastion(client_key.public.clone()).await;
    let known_hosts = directory.path().join("known_hosts");
    let ssh_entry = SshEntry {
        host: "127.0.0.1".to_owned(),
        port: Some(bastion.port),
        user: Some("deploy".to_owned()),
        key_file: Some(client_key.path.clone()),
        agent: Some(false),
        known_hosts: Some(known_hosts.clone()),
        ..SshEntry::default()
    };
    let first = Connector::new(Arc::new(tunnel_settings(&scratch, ssh_entry, None)));
    let session = first
        .connect()
        .await
        .expect("a local host is recorded on first use");
    assert_eq!(session.details.via, Via::Ssh);
    let recorded = std::fs::read_to_string(&known_hosts).unwrap();
    assert!(
        recorded.contains(&format!("[127.0.0.1]:{}", bastion.port)),
        "{recorded}"
    );
    drop(session);

    let again = Connector::new(Arc::new(tunnel_settings(
        &scratch,
        SshEntry {
            host: "127.0.0.1".to_owned(),
            port: Some(bastion.port),
            user: Some("deploy".to_owned()),
            key_file: Some(client_key.path.clone()),
            agent: Some(false),
            known_hosts: Some(known_hosts.clone()),
            ..SshEntry::default()
        },
        None,
    )));
    again.connect().await.expect("the learned key is now known");

    std::fs::remove_file(&known_hosts).unwrap();
    learn_known_hosts_path("127.0.0.1", bastion.port, &client_key.public, &known_hosts).unwrap();
    let error = again
        .connect()
        .await
        .expect_err("a key that differs from the recorded one is refused");
    assert_eq!(error.id(), ErrorId::SshFailed);
    assert!(error.to_string().contains("does not match"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_jump_host_chain_reaches_the_bastion_and_then_postgresql() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    if !support::requires_tcp_host(&scratch.host) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let client_key = write_client_key(directory.path());
    let first = start_bastion(client_key.public.clone()).await;
    let second = start_bastion(client_key.public.clone()).await;
    let known_hosts = directory.path().join("known_hosts");
    learn_known_hosts_path("127.0.0.1", first.port, &first.host_key, &known_hosts).unwrap();
    learn_known_hosts_path("127.0.0.1", second.port, &second.host_key, &known_hosts).unwrap();
    let settings = tunnel_settings(
        &scratch,
        SshEntry {
            host: "127.0.0.1".to_owned(),
            port: Some(second.port),
            user: Some("deploy".to_owned()),
            key_file: Some(client_key.path),
            agent: Some(false),
            known_hosts: Some(known_hosts),
            jump: Some(vec![format!("deploy@127.0.0.1:{}", first.port)]),
            ..SshEntry::default()
        },
        None,
    );
    let session = Connector::new(Arc::new(settings))
        .connect()
        .await
        .expect("the two-hop tunnel connects");
    assert_eq!(session.details.via, Via::Ssh);
    assert!(
        session.details.target.contains(" -> "),
        "{}",
        session.details.target
    );
    let one: i32 = session
        .client
        .query_one("SELECT 1", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(one, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wrong_key_is_refused_with_every_method_named() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    if !support::requires_tcp_host(&scratch.host) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let accepted = write_client_key(directory.path());
    let other_directory = tempfile::tempdir().unwrap();
    let rejected = write_client_key(other_directory.path());
    let bastion = start_bastion(accepted.public.clone()).await;
    let known_hosts = directory.path().join("known_hosts");
    learn_known_hosts_path("127.0.0.1", bastion.port, &bastion.host_key, &known_hosts).unwrap();
    let settings = tunnel_settings(
        &scratch,
        SshEntry {
            host: "127.0.0.1".to_owned(),
            port: Some(bastion.port),
            user: Some("deploy".to_owned()),
            key_file: Some(rejected.path),
            agent: Some(false),
            known_hosts: Some(known_hosts),
            ..SshEntry::default()
        },
        None,
    );
    let error = Connector::new(Arc::new(settings))
        .connect()
        .await
        .expect_err("the wrong key is refused");
    assert_eq!(error.id(), ErrorId::SshFailed);
    assert!(error.to_string().contains("refused for deploy"), "{error}");
}

#[cfg(unix)]
async fn start_agent(directory: &std::path::Path, key: &PrivateKey) -> PathBuf {
    let socket = directory.join("agent.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let connections = futures_util::stream::unfold(listener, |listener| async move {
        let next = listener.accept().await.map(|(stream, _)| stream);
        Some((next, listener))
    });
    tokio::spawn(async move {
        let _ = russh::keys::agent::server::serve(std::pin::pin!(connections), ()).await;
    });
    let mut client = russh::keys::agent::client::AgentClient::connect_uds(&socket)
        .await
        .unwrap();
    client.add_identity(key, &[]).await.unwrap();
    socket
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ssh_agent_holding_the_key_authenticates_the_tunnel() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    if !support::requires_tcp_host(&scratch.host) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let key = PrivateKey::random(&mut rand::rng(), ssh_key::Algorithm::Ed25519).unwrap();
    let bastion = start_bastion(key.public_key().clone()).await;
    let socket = start_agent(directory.path(), &key).await;
    let known_hosts = directory.path().join("known_hosts");
    learn_known_hosts_path("127.0.0.1", bastion.port, &bastion.host_key, &known_hosts).unwrap();
    let settings = tunnel_settings(
        &scratch,
        SshEntry {
            host: "127.0.0.1".to_owned(),
            port: Some(bastion.port),
            user: Some("deploy".to_owned()),
            agent: Some(true),
            known_hosts: Some(known_hosts.clone()),
            ..SshEntry::default()
        },
        None,
    );
    let hints = Hints {
        agent_socket: Some(socket.clone()),
        home: Some(directory.path().to_path_buf()),
        os_user: None,
    };
    let session = Connector::new(Arc::new(settings.clone()))
        .with_ssh_hints(hints)
        .connect()
        .await
        .expect("the agent key opens the tunnel");
    assert_eq!(session.details.via, Via::Ssh);
    let one: i32 = session
        .client
        .query_one("SELECT 1", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(one, 1);

    let without_agent = Connector::new(Arc::new(settings))
        .with_ssh_hints(Hints {
            agent_socket: None,
            home: Some(directory.path().to_path_buf()),
            os_user: None,
        })
        .connect()
        .await
        .unwrap_err();
    assert_eq!(without_agent.id(), ErrorId::SshFailed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ssh_config_alias_supplies_the_host_port_user_and_key() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    if !support::requires_tcp_host(&scratch.host) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let client_key = write_client_key(directory.path());
    let bastion = start_bastion(client_key.public.clone()).await;
    let known_hosts = directory.path().join("known_hosts");
    learn_known_hosts_path("127.0.0.1", bastion.port, &bastion.host_key, &known_hosts).unwrap();
    let config = directory.path().join("ssh_config");
    std::fs::write(
        &config,
        format!(
            "Host bastion-alias\n    HostName 127.0.0.1\n    Port {}\n    User deploy\n    IdentityFile {}\n",
            bastion.port,
            client_key.path.display()
        ),
    )
    .unwrap();
    let settings = tunnel_settings(
        &scratch,
        SshEntry {
            host: "bastion-alias".to_owned(),
            agent: Some(false),
            known_hosts: Some(known_hosts),
            config_file: Some(config),
            ..SshEntry::default()
        },
        None,
    );
    let session = Connector::new(Arc::new(settings))
        .connect()
        .await
        .expect("the alias resolves through the ssh config");
    assert_eq!(session.details.via, Via::Ssh);
    assert!(
        session.details.target.contains("deploy@127.0.0.1"),
        "{}",
        session.details.target
    );
    let one: i32 = session
        .client
        .query_one("SELECT 1", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(one, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pooled_engine_opens_one_tunnel_per_pooled_connection() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    if !support::requires_tcp_host(&scratch.host) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let client_key = write_client_key(directory.path());
    let bastion = start_bastion(client_key.public.clone()).await;
    let known_hosts = directory.path().join("known_hosts");
    learn_known_hosts_path("127.0.0.1", bastion.port, &bastion.host_key, &known_hosts).unwrap();
    let settings = tunnel_settings(
        &scratch,
        SshEntry {
            host: "127.0.0.1".to_owned(),
            port: Some(bastion.port),
            user: Some("deploy".to_owned()),
            key_file: Some(client_key.path.clone()),
            agent: Some(false),
            known_hosts: Some(known_hosts),
            ..SshEntry::default()
        },
        None,
    );
    let engine = ownpg_core::engine::Engine::start_pooled(Arc::new(settings), Hints::default())
        .await
        .expect("the pooled engine starts through the tunnel");
    assert_eq!(engine.pool_size(), Some(4));
    let caps = ownpg_core::shape::Caps {
        row_cap: 10,
        byte_cap: 100_000,
        cell_cap: ownpg_core::shape::CELL_CAP_BYTES,
    };
    let alice = engine.begin_transaction("alice").await.unwrap();
    let bob = engine.begin_transaction("bob").await.unwrap();
    let distinct_pids = engine
        .run_read(
            "SELECT count(DISTINCT pid) FROM pg_stat_activity WHERE application_name LIKE 'ownpg/%' AND datname = current_database()",
            caps,
        )
        .await
        .unwrap();
    let row_count: i64 = distinct_pids.rows[0][0]
        .as_ref()
        .map(Cell::text)
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        row_count >= 3,
        "{row_count} tunneled connections for two handles and a read"
    );
    engine.rollback(&alice.id, "alice").await.unwrap();
    engine.rollback(&bob.id, "bob").await.unwrap();
    engine.release_everything().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_statement_running_through_a_tunnel_can_be_cancelled() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    if !support::requires_tcp_host(&scratch.host) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let client_key = write_client_key(directory.path());
    let bastion = start_bastion(client_key.public.clone()).await;
    let known_hosts = directory.path().join("known_hosts");
    learn_known_hosts_path("127.0.0.1", bastion.port, &bastion.host_key, &known_hosts).unwrap();
    let settings = tunnel_settings(
        &scratch,
        SshEntry {
            host: "127.0.0.1".to_owned(),
            port: Some(bastion.port),
            user: Some("deploy".to_owned()),
            key_file: Some(client_key.path.clone()),
            agent: Some(false),
            known_hosts: Some(known_hosts),
            ..SshEntry::default()
        },
        None,
    );
    let connector = Connector::new(Arc::new(settings)).with_ssh_hints(Hints::default());
    let session = Arc::new(connector.connect().await.expect("the tunnel connects"));
    let running = {
        let session = Arc::clone(&session);
        tokio::spawn(async move { session.client.batch_execute("SELECT pg_sleep(30)").await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let started = std::time::Instant::now();
    session
        .cancel_running_statement()
        .await
        .expect("the cancel request travels through the tunnel");
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), running)
        .await
        .expect("the statement stops soon after the cancel")
        .unwrap();
    let error = outcome.expect_err("the sleep was cancelled");
    assert_eq!(
        error.code(),
        Some(&tokio_postgres::error::SqlState::QUERY_CANCELED)
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
}

#[cfg(unix)]
struct RealServer {
    port: u16,
    known_hosts: PathBuf,
    client_config: PathBuf,
    process: std::process::Child,
}

#[cfg(unix)]
impl Drop for RealServer {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

#[cfg(unix)]
fn make_key(path: &std::path::Path, kind: &str, bits: &str, passphrase: &str, form: &str) {
    let made = std::process::Command::new("ssh-keygen")
        .args([
            "-q", "-t", kind, "-b", bits, "-m", form, "-N", passphrase, "-f",
        ])
        .arg(path)
        .status()
        .unwrap();
    assert!(made.success(), "{kind} {bits}");
}

#[cfg(unix)]
async fn start_real_server(folder: &std::path::Path, keys: &[PathBuf]) -> Option<RealServer> {
    let program = [
        "/usr/sbin/sshd",
        "/usr/local/sbin/sshd",
        "/opt/homebrew/sbin/sshd",
    ]
    .into_iter()
    .find(|program| std::path::Path::new(program).is_file())?;
    let host_key = folder.join("host_key");
    make_key(&host_key, "ed25519", "256", "", "RFC4716");
    let public_key = |path: &PathBuf| std::fs::read_to_string(path.with_extension("pub")).unwrap();
    let authorized: String = keys.iter().map(public_key).collect();
    std::fs::write(folder.join("authorized"), authorized).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let config = folder.join("sshd_config");
    std::fs::write(
        &config,
        format!(
            "Port {port}\nListenAddress 127.0.0.1\nHostKey {}\nPidFile none\nAuthorizedKeysFile {}\nStrictModes no\nUsePAM no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\nAllowTcpForwarding yes\n",
            host_key.display(),
            folder.join("authorized").display()
        ),
    )
    .unwrap();
    let process = std::process::Command::new(program)
        .args(["-D", "-e", "-f"])
        .arg(&config)
        .stderr(std::fs::File::create(folder.join("sshd.log")).unwrap())
        .spawn()
        .unwrap();
    let known_hosts = folder.join("known_hosts");
    std::fs::write(
        &known_hosts,
        format!("[127.0.0.1]:{port} {}", public_key(&host_key)),
    )
    .unwrap();
    let client_config = folder.join("client_config");
    std::fs::write(&client_config, "Host *\n  IdentitiesOnly yes\n").unwrap();
    for _ in 0..100 {
        if tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok()
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    Some(RealServer {
        port,
        known_hosts,
        client_config,
        process,
    })
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keys_of_every_usual_type_sign_in_without_the_ssh_program() {
    let Some(scratch) = support::scratch().await else {
        return;
    };
    let Ok(user) = std::env::var("USER") else {
        return;
    };
    if !support::requires_tcp_host(&scratch.host) {
        return;
    }
    let folder = tempfile::tempdir().unwrap();
    let kinds = [
        ("ecdsa", "256", "", "RFC4716"),
        ("ecdsa", "384", "", "RFC4716"),
        ("ecdsa", "521", "a phrase", "RFC4716"),
        ("rsa", "2048", "", "RFC4716"),
        ("rsa", "3072", "a phrase", "RFC4716"),
        ("rsa", "4096", "", "RFC4716"),
        ("rsa", "2048", "", "PEM"),
        ("rsa", "3072", "", "PKCS8"),
    ];
    let keys: Vec<PathBuf> = kinds
        .iter()
        .enumerate()
        .map(|(index, (kind, bits, passphrase, form))| {
            let path = folder.path().join(format!("key{index}"));
            make_key(&path, kind, bits, passphrase, form);
            path
        })
        .collect();
    let Some(server) = start_real_server(folder.path(), &keys).await else {
        eprintln!("sshd is not installed; the test of the key types is skipped");
        return;
    };
    for ((kind, bits, passphrase, form), key) in kinds.iter().zip(&keys) {
        let mut file = ProfileFile::default();
        file.profiles.insert(
            "tunnel".to_owned(),
            ProfileEntry {
                database: Some(scratch.database.clone()),
                host: Some(scratch.host.clone()),
                port: Some(scratch.port),
                user: Some(scratch.user.clone()),
                ssh: Some(SshEntry {
                    host: "127.0.0.1".to_owned(),
                    port: Some(server.port),
                    user: Some(user.clone()),
                    key_file: Some(key.clone()),
                    agent: Some(false),
                    known_hosts: Some(server.known_hosts.clone()),
                    config_file: Some(server.client_config.clone()),
                    password_env: (!passphrase.is_empty()).then(|| "KEY_PHRASE".to_owned()),
                    ..SshEntry::default()
                }),
                ..ProfileEntry::default()
            },
        );
        file.save(&scratch.paths.config_file).unwrap();
        let env = Environment::new(
            BTreeMap::from([("KEY_PHRASE".to_owned(), (*passphrase).to_owned())]),
            None,
            Some(user.clone()),
        );
        let settings = resolve(
            FlagLayer {
                profile: Some("tunnel".to_owned()),
                ..FlagLayer::default()
            },
            Sources {
                env: &env,
                paths: scratch.paths.clone(),
                keychain: None,
            },
        )
        .unwrap()
        .0;
        let what = format!(
            "{kind} {bits} {form}, passphrase {}",
            !passphrase.is_empty()
        );
        let session = Connector::new(Arc::new(settings))
            .connect()
            .await
            .unwrap_or_else(|error| {
                let log = std::fs::read_to_string(folder.path().join("sshd.log"));
                panic!("{what}: {error}\n{}", log.unwrap_or_default())
            });
        let target = &session.details.target;
        assert!(!target.contains("(system ssh)"), "{what}: {target}");
        let one: i32 = session
            .client
            .query_one("SELECT 1", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(one, 1, "{what}");
        session.canceller().cancel().await.unwrap();
    }
}
