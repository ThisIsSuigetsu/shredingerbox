//! Restore only settings still owned by this connection.
#[cfg(target_os = "macos")]
pub use mac::Proxy;
#[cfg(windows)]
pub use windows::Proxy;

#[cfg(any(target_os = "macos", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod mac {
    use std::process::Command;
    const BYPASS: &[&str] = &[
        "localhost",
        "127.0.0.1",
        "*.local",
        "169.254/16",
        "10.0.0.0/8",
        "172.16.0.0/12",
        "192.168.0.0/16",
    ];
    const TYPES: &[&str] = &["webproxy", "securewebproxy", "socksfirewallproxy"];

    fn run(args: &[&str]) -> Result<String, String> {
        let out = Command::new("/usr/sbin/networksetup")
            .args(args)
            .env("LC_ALL", "C")
            .output()
            .map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if !out.status.success() || text.contains("** Error") {
            return Err(format!("{text} {}", String::from_utf8_lossy(&out.stderr)));
        }
        Ok(text)
    }

    #[derive(Debug, PartialEq)]
    struct Endpoint {
        enabled: bool,
        host: String,
        port: String,
    }

    fn parse(text: &str) -> Result<Endpoint, String> {
        let field = |key: &str| {
            text.lines()
                .find_map(|line| line.strip_prefix(key))
                .map(str::trim)
                .ok_or_else(|| format!("networksetup: {key}"))
        };
        // networksetup cannot export passwords. Leave authenticated services untouched.
        if field("Authenticated Proxy Enabled:")? != "0" {
            return Err("Authenticated proxy".into());
        }
        Ok(Endpoint {
            enabled: match field("Enabled:")? {
                "Yes" => true,
                "No" => false,
                _ => return Err("Unknown proxy state".into()),
            },
            host: field("Server:")?.into(),
            port: field("Port:")?.into(),
        })
    }

    fn read(service: &str, kind: &str) -> Result<Endpoint, String> {
        parse(&run(&[&format!("-get{kind}"), service])?)
    }

    fn bypass(service: &str) -> Result<Vec<String>, String> {
        let text = run(&["-getproxybypassdomains", service])?;
        if text.starts_with("There aren't any ") || text.is_empty() {
            return Ok(vec![]);
        }
        Ok(text.lines().map(String::from).collect())
    }

    fn set_bypass(service: &str, domains: &[&str]) -> Result<(), String> {
        let mut args = vec!["-setproxybypassdomains", service];
        args.extend_from_slice(if domains.is_empty() {
            &["Empty"]
        } else {
            domains
        });
        run(&args).map(|_| ())
    }

    struct Service {
        name: String,
        port: String,
        endpoints: Vec<(&'static str, Endpoint)>,
        bypass: Option<Vec<String>>,
    }

    impl Service {
        fn install(name: &str, port: u16) -> Result<Self, String> {
            let mut session = Self {
                name: name.into(),
                port: port.to_string(),
                endpoints: vec![],
                bypass: None,
            };
            let domains = bypass(name)?;
            let previous = TYPES
                .iter()
                .map(|kind| read(name, kind))
                .collect::<Result<Vec<_>, _>>()?;
            for (&kind, old) in TYPES.iter().zip(previous) {
                run(&[&format!("-set{kind}"), name, "127.0.0.1", &session.port])?;
                session.endpoints.push((kind, old));
            }
            set_bypass(name, BYPASS)?;
            session.bypass = Some(domains);
            Ok(session)
        }
    }

    impl Drop for Service {
        fn drop(&mut self) {
            for (kind, old) in &self.endpoints {
                let Ok(current) = read(&self.name, kind) else {
                    continue;
                };
                if current.host != "127.0.0.1" || current.port != self.port {
                    continue;
                }
                let state = format!("-set{kind}state");
                if !old.enabled || !current.enabled {
                    let _ = run(&[&state, &self.name, "off"]);
                }
                let _ = run(&[&format!("-set{kind}"), &self.name, &old.host, &old.port]);
                if !old.enabled || !current.enabled {
                    let _ = run(&[&state, &self.name, "off"]);
                }
            }
            if let Some(old) = &self.bypass {
                if bypass(&self.name).is_ok_and(|domains| domains == BYPASS) {
                    let _ = set_bypass(
                        &self.name,
                        &old.iter().map(String::as_str).collect::<Vec<_>>(),
                    );
                }
            }
        }
    }

    pub struct Proxy {
        _services: Vec<Service>,
    }

    impl Proxy {
        pub fn install(port: u16) -> Result<Self, String> {
            let list = run(&["-listallnetworkservices"])?;
            let services: Vec<_> = list
                .lines()
                .skip(1)
                .filter(|s| !s.is_empty() && !s.starts_with('*'))
                .map(|s| Service::install(s, port))
                .collect::<Result<_, _>>()?;
            if services.is_empty() {
                return Err("No network services".into());
            }
            Ok(Self {
                _services: services,
            })
        }
    }

    #[test]
    fn preserves_disabled_proxy_and_rejects_credentials() {
        let output = "Enabled: No\nServer: example.org\nPort: 3128\nAuthenticated Proxy Enabled: 0";
        assert_eq!(
            parse(output).unwrap(),
            Endpoint {
                enabled: false,
                host: "example.org".into(),
                port: "3128".into()
            }
        );
        assert!(parse(&output.replace("Enabled: 0", "Enabled: 1")).is_err());
    }
}

#[cfg(windows)]
mod windows {
    use crate::system::win::refresh_inet;
    use winreg::{enums::HKEY_CURRENT_USER, types::ToRegValue, RegKey, RegValue};
    const INET_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";
    const BYPASS: &str = "localhost;127.*;10.*;172.16.*;172.17.*;172.18.*;172.19.*;172.2*;172.30.*;172.31.*;192.168.*;<local>";

    pub struct Proxy {
        applied: Vec<(&'static str, Option<RegValue>, RegValue)>,
    }

    fn key() -> std::io::Result<RegKey> {
        RegKey::predef(HKEY_CURRENT_USER)
            .create_subkey(INET_KEY)
            .map(|(key, _)| key)
    }

    impl Proxy {
        pub fn install(port: u16) -> Result<Self, String> {
            let key = key().map_err(|e| e.to_string())?;
            let mut session = Self {
                applied: Vec::new(),
            };
            for (name, value) in [
                ("ProxyServer", format!("127.0.0.1:{port}").to_reg_value()),
                ("ProxyOverride", BYPASS.to_reg_value()),
                ("ProxyEnable", 1u32.to_reg_value()),
            ] {
                let old = match key.get_raw_value(name) {
                    Ok(value) => Some(value),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                    Err(e) => return Err(e.to_string()),
                };
                key.set_raw_value(name, &value).map_err(|e| e.to_string())?;
                session.applied.push((name, old, value));
            }
            refresh_inet();
            Ok(session)
        }
    }

    impl Drop for Proxy {
        fn drop(&mut self) {
            let Ok(key) = key() else { return };
            let owns = |name: &str, value: &RegValue| {
                key.get_raw_value(name)
                    .is_ok_and(|v| v.bytes == value.bytes && v.vtype == value.vtype)
            };
            // A different proxy may have taken over, including its enabled flag.
            let same_server = self
                .applied
                .first()
                .is_some_and(|(name, _, v)| owns(name, v));
            for (name, old, value) in self.applied.drain(..).rev() {
                if !owns(name, &value) || (name == "ProxyEnable" && !same_server) {
                    continue;
                }
                let _ = match old {
                    Some(v) => key.set_raw_value(name, &v),
                    None => key.delete_value(name),
                };
            }
            refresh_inet();
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
pub struct Proxy;
#[cfg(not(any(windows, target_os = "macos")))]
impl Proxy {
    pub fn install(_: u16) -> Result<Self, String> {
        Ok(Self)
    }
}
