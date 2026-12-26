use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Child, Command, ExitStatus};
use std::thread::sleep;
use std::time::{Duration, Instant};

use sqlx::PgPool;
use url::Url;

const PATIENCE: Duration = Duration::from_secs(20);

struct Server {
    process: Child,
    address: SocketAddr,
}

impl Server {
    /// The real binary on a free port, once it is ready.
    fn start(pool: &PgPool, drain_seconds: &str) -> Self {
        let mut database = Url::parse(&std::env::var("DATABASE_URL").expect("DATABASE_URL"))
            .expect("database url");
        database.set_path(pool.connect_options().get_database().expect("database"));
        let address = TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("free port");
        let process = Command::new(env!("CARGO_BIN_EXE_fantasma"))
            .arg("serve")
            .env("FANTASMA_DATABASE_URL", database.as_str())
            .env("FANTASMA_LISTEN", address.to_string())
            .env("FANTASMA_DRAIN_SECONDS", drain_seconds)
            .env(
                "FANTASMA_KEY_ENCRYPTION_KEY",
                "KioqKioqKioqKioqKioqKioqKioqKioqKioqKioqKio=",
            )
            .spawn()
            .expect("start");
        let server = Self { process, address };
        server.wait_for_ready(Some(204));
        server
    }

    /// The status of a request on a new connection, or nothing once the port is closed.
    fn status(&self, path: &str) -> Option<u16> {
        let mut stream = TcpStream::connect(self.address).ok()?;
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            self.address
        )
        .ok()?;
        let mut response = String::new();
        stream.read_to_string(&mut response).ok()?;
        response.split(' ').nth(1)?.parse().ok()
    }

    fn wait_for_ready(&self, wanted: Option<u16>) {
        let start = Instant::now();
        while self.status("/readyz") != wanted {
            assert!(
                start.elapsed() < PATIENCE,
                "/readyz never became {wanted:?}"
            );
            sleep(Duration::from_millis(20));
        }
    }

    fn terminate(&self) {
        let sent = Command::new("kill")
            .args(["-TERM", &self.process.id().to_string()])
            .status()
            .expect("kill");
        assert!(sent.success());
    }

    fn wait_for_exit(&mut self) -> ExitStatus {
        let start = Instant::now();
        loop {
            if let Some(status) = self.process.try_wait().expect("wait") {
                return status;
            }
            assert!(start.elapsed() < PATIENCE, "the server never stopped");
            sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_draining_server_reports_unready_and_keeps_serving(pool: PgPool) {
    let mut server = Server::start(&pool, "600");
    server.terminate();
    server.wait_for_ready(Some(503));
    assert_eq!(
        server.status("/.well-known/openid-configuration"),
        Some(200)
    );
    server.terminate();
    assert!(server.wait_for_exit().success());
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_server_stops_by_itself_when_the_drain_ends(pool: PgPool) {
    for drain_seconds in ["0", "1"] {
        let mut server = Server::start(&pool, drain_seconds);
        server.terminate();
        assert!(server.wait_for_exit().success());
    }
}
