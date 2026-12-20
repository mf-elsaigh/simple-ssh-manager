//! Import connections from an Ásbrú Connection Manager export (`pac_export.yml`).
//!
//! The export is a flat YAML map of `uuid -> entry`. Entries with `_is_group: 1`
//! are folders; the others are connections. Each entry has a `parent` uuid, so
//! a connection's group path is rebuilt by walking parents up to the root
//! (`__PAC__EXPORTED__` / `__PAC__ROOT__`, or any uuid not in the file).
//!
//! Only `method: SSH` connections are imported; SFTP/RDP/VNC/etc. are skipped
//! because this app only opens SSH terminals.

use serde_yaml::{Mapping, Value};

use crate::store::Server;

#[derive(Debug, Default)]
pub struct ImportResult {
    pub servers: Vec<Server>,
    /// (connection name, method) of entries skipped as non-SSH.
    pub skipped: Vec<(String, String)>,
}

pub fn parse(yaml: &str) -> Result<ImportResult, String> {
    let root: Value = serde_yaml::from_str(yaml).map_err(|e| format!("Invalid YAML: {e}"))?;
    let map = root.as_mapping().ok_or("Not an Ásbrú export: top level is not a map")?;

    let mut out = ImportResult::default();
    for (key, entry) in map {
        let Some(uuid) = key.as_str() else { continue };
        if uuid.starts_with("__PAC__") {
            continue;
        }
        let Some(e) = entry.as_mapping() else { continue };
        if num(e, "_is_group") == 1 {
            continue;
        }
        let name = text(e, "name");
        let method = text(e, "method");
        if !method.eq_ignore_ascii_case("ssh") {
            out.skipped.push((name, method));
            continue;
        }
        let host = text(e, "ip");
        if host.is_empty() {
            out.skipped.push((name, "no host".into()));
            continue;
        }

        let auth = text(e, "auth type");
        let password = if auth == "userpass" { text(e, "pass") } else { String::new() };
        let keyfile = if auth == "publickey" { private_key_path(&text(e, "public key")) } else { String::new() };
        let port = match num(e, "port") {
            p @ 1..=65535 if p != 22 => p as u16,
            _ => 0,
        };

        out.servers.push(Server {
            name: if name.is_empty() { host.clone() } else { name },
            host,
            user: text(e, "user"),
            group: group_path(map, &text(e, "parent")),
            password,
            keyfile,
            port,
            color: String::new(),
        });
    }
    out.servers.sort_by(|a, b| (&a.group, &a.name).cmp(&(&b.group, &b.name)));
    if out.servers.is_empty() && out.skipped.is_empty() {
        return Err("No connections found — is this an Ásbrú export file?".into());
    }
    Ok(out)
}

/// Ásbrú stores the key path it was configured with, which is often the `.pub`
/// file. `ssh -i` needs the private key, so drop a trailing `.pub`.
fn private_key_path(p: &str) -> String {
    p.strip_suffix(".pub").unwrap_or(p).to_string()
}

/// Group names from the root down to `parent`, joined with `/`.
fn group_path(map: &Mapping, parent: &str) -> String {
    let mut names = Vec::new();
    let mut cur = parent.to_string();
    // Bound the walk in case of a malformed (cyclic) parent chain.
    for _ in 0..64 {
        if cur.is_empty() || cur.starts_with("__PAC__") {
            break;
        }
        let Some(g) = map.get(cur.as_str()).and_then(Value::as_mapping) else { break };
        // '/' is our group separator; keep it out of individual names.
        let n = text(g, "name").replace('/', "-");
        if !n.is_empty() {
            names.push(n);
        }
        cur = text(g, "parent");
    }
    names.reverse();
    names.join("/")
}

fn text(m: &Mapping, k: &str) -> String {
    match m.get(k) {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn num(m: &Mapping, k: &str) -> i64 {
    match m.get(k) {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
__PAC__EXPORTED__:
  children:
    g1: 1
g1:
  _is_group: 1
  name: Prod
  parent: __PAC__EXPORTED__
g2:
  _is_group: 1
  name: DB
  parent: g1
c1:
  _is_group: 0
  name: db1
  method: SSH
  ip: 10.0.0.1
  port: 50022
  user: root
  auth type: userpass
  pass: s3cret
  parent: g2
c2:
  _is_group: 0
  name: web
  method: SSH
  ip: 10.0.0.2
  port: 22
  user: debian
  auth type: publickey
  pass: ignored
  public key: /home/me/.ssh/id_rsa.pub
  parent: g1
c3:
  _is_group: 0
  name: files
  method: SFTP
  ip: 10.0.0.3
  parent: g1
"#;

    #[test]
    fn parses_sample() {
        let r = parse(SAMPLE).unwrap();
        assert_eq!(r.skipped, vec![("files".to_string(), "SFTP".to_string())]);
        let db = r.servers.iter().find(|s| s.name == "db1").unwrap();
        assert_eq!(db.group, "Prod/DB");
        assert_eq!(db.port, 50022);
        assert_eq!(db.password, "s3cret");
        assert!(db.keyfile.is_empty());
        let web = r.servers.iter().find(|s| s.name == "web").unwrap();
        assert_eq!(web.group, "Prod");
        assert_eq!(web.port, 0);
        assert!(web.password.is_empty());
        assert_eq!(web.keyfile, "/home/me/.ssh/id_rsa");
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse("- a\n- b\n").is_err());
        assert!(parse("foo: bar\n").is_err());
    }
}
