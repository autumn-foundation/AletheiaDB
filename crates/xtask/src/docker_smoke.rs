//! Smoke and durability test of a built container image (Issue #3381).
//!
//! 1. It refuses to boot with no bootstrap key: auth is on by default (#3350).
//! 2. It boots with a bootstrap key and signing secret; the healthcheck
//!    reports healthy.
//! 3. Create a node, read it back, and read it with an `AS OF` query over
//!    the HTTP API.
//! 4. The volume survives a clean restart (SIGTERM) and a hard kill
//!    (SIGKILL, then WAL recovery) with no data lost.

use std::io::Read;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde_json::Value;
use smop::sh;

/// Host port the container's 1963 is published on, unless `SMOKE_PORT` is set.
pub const DEFAULT_PORT: u16 = 19_630;
/// The `prod` profile refuses to start without a trusted-host list. The
/// smoke test and the image's HEALTHCHECK reach the server on loopback.
pub const TRUSTED_HOSTS: &str = "AUTUMN_SECURITY__TRUSTED_HOSTS__HOSTS=localhost,127.0.0.1";

fn log(step: &str) {
    println!("\n== {step}");
}

/// Names and secrets of one smoke run.
struct Run {
    image: String,
    name: String,
    volume: String,
    admin_key: String,
    signing_secret: String,
    base: String,
}

impl Drop for Run {
    fn drop(&mut self) {
        for c in [self.name.clone(), format!("{}_nokey", self.name)] {
            let _ = sh::cmd("docker").args(["rm", "-f", &c]).quiet().run();
        }
        let _ = sh::cmd("docker")
            .args(["volume", "rm", &self.volume])
            .quiet()
            .run();
    }
}

/// `n` random bytes as lowercase hex.
fn random_hex(n: usize) -> Result<String> {
    use std::fmt::Write as _;
    let mut buf = vec![0_u8; n];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .context("cannot read /dev/urandom")?;
    Ok(buf.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    }))
}

/// The value at the dotted `path` of `json` (`data.id`, `rows.0.name`), as text.
#[must_use]
pub fn json_field(json: &Value, path: &str) -> Option<String> {
    let mut cur = json;
    for part in path.split('.') {
        cur = match part.parse::<usize>() {
            Ok(i) if cur.is_array() => cur.get(i)?,
            _ => cur.get(part)?,
        };
    }
    Some(match cur {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    })
}

/// The `/query` body of an `AS OF` read at `micros` since the epoch.
#[must_use]
pub fn as_of_query(micros: u128) -> String {
    serde_json::json!({
        "operation": "execute_query",
        "query": format!("AS OF '{micros}' MATCH (n:Person) RETURN n"),
    })
    .to_string()
}

impl Run {
    fn docker(args: &[&str]) -> Result<String> {
        sh::cmd("docker").args(args).output()
    }

    fn inspect(name: &str, format: &str) -> String {
        Self::docker(&["inspect", "-f", format, name]).unwrap_or_else(|_| "missing".to_owned())
    }

    fn tail_logs(name: &str) {
        let _ = sh::shell(&format!("docker logs {name} 2>&1 | tail -20")).run();
    }

    fn wait_healthy(&self, timeout: Duration) -> Result<()> {
        let started = Instant::now();
        while started.elapsed() < timeout {
            if Self::inspect(&self.name, "{{.State.Health.Status}}") == "healthy" {
                return Ok(());
            }
            if Self::inspect(&self.name, "{{.State.Running}}") == "false" {
                break;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        Self::tail_logs(&self.name);
        bail!("container {} did not become healthy", self.name)
    }

    fn api(&self, body: &str) -> Result<String> {
        sh::cmd("curl")
            .args(["-fsS", "-X", "POST", &format!("{}/query", self.base)])
            .args(["-H", &format!("x-api-key: {}", self.admin_key)])
            .args(["-H", "content-type: application/json", "-d", body])
            .output()
    }

    fn get_node(&self, id: &str) -> Result<String> {
        self.api(&format!("{{\"operation\":\"get_node\",\"node_id\":{id}}}"))
    }

    fn refuses_without_key(&self) -> Result<()> {
        log("1. Refuses to boot with no bootstrap key");
        let nokey = format!("{}_nokey", self.name);
        Self::docker(&[
            "run",
            "-d",
            "--name",
            &nokey,
            "-e",
            &format!("AUTUMN_SECURITY__SIGNING_SECRET={}", self.signing_secret),
            "-e",
            TRUSTED_HOSTS,
            &self.image,
        ])?;
        std::thread::sleep(Duration::from_secs(6));
        if Self::inspect(&nokey, "{{.State.Running}}") == "true" {
            Self::tail_logs(&nokey);
            bail!("container stayed up without a bootstrap key (auth-off regression)");
        }
        println!("OK: container exited without a bootstrap key");
        let _ = Self::docker(&["rm", "-f", &nokey]);
        Ok(())
    }

    fn boots_healthy(&self, port: u16) -> Result<()> {
        log("2. Boots with a bootstrap key; healthcheck -> healthy");
        Self::docker(&["volume", "create", &self.volume])?;
        let started = Instant::now();
        Self::docker(&[
            "run",
            "-d",
            "--name",
            &self.name,
            "-p",
            &format!("{port}:1963"),
            "-e",
            &format!("ALETHEIADB_BOOTSTRAP_ADMIN_KEY={}", self.admin_key),
            "-e",
            &format!("AUTUMN_SECURITY__SIGNING_SECRET={}", self.signing_secret),
            "-e",
            TRUSTED_HOSTS,
            "-v",
            &format!("{}:/var/lib/aletheiadb", self.volume),
            &self.image,
        ])?;
        self.wait_healthy(Duration::from_secs(60))?;
        println!("OK: healthy in {:.1}s", started.elapsed().as_secs_f64());
        Ok(())
    }

    fn create_and_query(&self) -> Result<String> {
        log("3. create node -> query it -> AS OF query");
        let created = self
            .api(r#"{"operation":"create_node","label":"Person","properties":{"name":"Alice"}}"#)?;
        println!("create: {created}");
        let parsed: Value =
            serde_json::from_str(&created).context("create response is not JSON")?;
        let id = json_field(&parsed, "data.id").context("no node id in create response")?;
        println!("OK: created node {id}");
        if !self.get_node(&id)?.contains("\"Alice\"") {
            bail!("get_node did not return Alice");
        }
        println!("OK: queried node back");
        // AS OF takes microseconds since the epoch. Read the clock after a
        // pause so "now" is strictly after the create.
        std::thread::sleep(Duration::from_secs(1));
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("clock before 1970")?
            .as_micros();
        let as_of = self.api(&as_of_query(now))?;
        println!("as-of: {as_of}");
        if !as_of.contains("\"Alice\"") {
            bail!("AS OF query did not return Alice");
        }
        println!("OK: AS OF query returned the node");
        Ok(id)
    }

    fn survives(&self, id: &str, how: &str, stop: &str) -> Result<()> {
        Self::docker(&[stop, &self.name])?;
        Self::docker(&["start", &self.name])?;
        self.wait_healthy(Duration::from_secs(60))?;
        if !self.get_node(id)?.contains("\"Alice\"") {
            bail!("node lost after {how}");
        }
        println!("OK: node survived {how}");
        Ok(())
    }
}

/// Run every check against `image`.
///
/// # Errors
///
/// Returns an error naming the first check that failed.
pub fn run(image: &str) -> Result<()> {
    let port = std::env::var("SMOKE_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(DEFAULT_PORT);
    let pid = std::process::id();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    let run = Run {
        image: image.to_owned(),
        name: format!("aletheiadb_smoke_{pid}"),
        volume: format!("aletheiadb_smoke_{pid}"),
        admin_key: format!("smoke-admin-{stamp}-{}", random_hex(4)?),
        signing_secret: random_hex(32)?,
        base: format!("http://127.0.0.1:{port}"),
    };
    run.refuses_without_key()?;
    run.boots_healthy(port)?;
    let id = run.create_and_query()?;
    log("4a. Clean restart (SIGTERM) preserves data");
    run.survives(&id, "clean restart", "stop")?;
    log("4b. Hard kill (SIGKILL) preserves data via WAL recovery");
    run.survives(&id, "hard kill (WAL recovery)", "kill")?;
    log("ALL SMOKE + DURABILITY CHECKS PASSED");
    Ok(())
}

#[cfg(test)]
mod tests;
