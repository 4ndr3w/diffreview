//! Read-only reuse of personal access tokens saved by Gitea's tea CLI.

use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

use serde::Deserialize;
use ureq::http::Uri;

#[derive(Deserialize)]
struct TeaConfig {
    #[serde(default)]
    logins: Vec<Login>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Login {
    url: String,
    token: String,
    default: bool,
    auth_method: String,
    refresh_token: String,
}

pub fn token_for(pr_host: &str) -> Option<String> {
    let home = env::home_dir();
    let xdg_config_home = env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    token_for_home(pr_host, xdg_config_home.as_deref(), home.as_deref())
}

fn token_for_home(
    pr_host: &str,
    xdg_config_home: Option<&Path>,
    home: Option<&Path>,
) -> Option<String> {
    let target = pr_host.parse::<Uri>().ok()?;
    if target.scheme_str() != Some("https")
        || pr_host.contains('#')
        || target.path() != "/"
        || target.query().is_some()
    {
        return None;
    }
    let config_home = xdg_config_home
        .and_then(|path| expand_config_home(path, home))
        .or_else(|| default_config_home(home));
    let text = match config_home.map(|root| fs::read_to_string(root.join("tea/config.yml"))) {
        Some(Ok(text)) => text,
        Some(Err(error)) if error.kind() != io::ErrorKind::NotFound => return None,
        _ => fs::read_to_string(home?.join(".tea/tea.yml")).ok()?,
    };
    // Optional lookup: don't break public PRs or reveal YAML diagnostics,
    // which may quote token values from the source file.
    let config: TeaConfig = serde_saphyr::from_str(&text).ok()?;

    let mut matches = config.logins.into_iter().filter(|login| {
        login.auth_method != "oauth"
            && login.refresh_token.is_empty()
            && !login.token.trim().is_empty()
            && !login.url.contains('#')
            && login.url.parse::<Uri>().is_ok_and(|url| {
                // diffreview currently only supports instances at the web root.
                url.path() == "/" && url.query().is_none() && same_origin(&target, &url)
            })
    });
    let first = matches.next()?;
    if first.default {
        Some(first.token)
    } else {
        Some(matches.find(|login| login.default).unwrap_or(first).token)
    }
}

fn expand_config_home(path: &Path, home: Option<&Path>) -> Option<PathBuf> {
    if path.is_absolute() {
        return Some(path.to_path_buf());
    }
    let text = path.to_str()?;
    let suffix = if cfg!(windows) {
        text.strip_prefix("%USERPROFILE%")?
    } else {
        text.strip_prefix('~')
            .or_else(|| text.strip_prefix("$HOME"))?
    };
    // Tea joins the suffix to the home directory, including a leading slash.
    // Use components to ensure a Windows drive prefix cannot replace the home.
    let mut expanded = home?.to_path_buf();
    for part in Path::new(suffix).components() {
        match part {
            std::path::Component::Prefix(_) => return None,
            std::path::Component::RootDir => (),
            _ => expanded.push(part.as_os_str()),
        }
    }
    expanded.is_absolute().then_some(expanded)
}

#[cfg(target_os = "macos")]
fn default_config_home(home: Option<&Path>) -> Option<PathBuf> {
    Some(home?.join("Library/Application Support"))
}

#[cfg(windows)]
fn default_config_home(home: Option<&Path>) -> Option<PathBuf> {
    dirs::data_local_dir()
        .or_else(|| {
            env::var_os("LOCALAPPDATA")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
        })
        .or_else(|| home.map(|home| home.join("AppData/Local")))
}

#[cfg(not(any(target_os = "macos", windows)))]
fn default_config_home(home: Option<&Path>) -> Option<PathBuf> {
    Some(home?.join(".config"))
}

fn same_origin(left: &Uri, right: &Uri) -> bool {
    fn origin(uri: &Uri) -> Option<(&str, &str, u16)> {
        let scheme = uri.scheme_str()?;
        let default_port = match scheme {
            "https" => 443,
            "http" => 80,
            _ => return None,
        };
        let authority = uri.authority()?.as_str();
        let host = uri.host()?;
        if host.is_empty() || authority.contains('@') {
            return None;
        }
        let port = if authority.len() == host.len() {
            default_port
        } else {
            uri.port_u16()?
        };
        Some((scheme, host, port))
    }
    match (origin(left), origin(right)) {
        (Some((a, b, c)), Some((x, y, z))) => a == x && b.eq_ignore_ascii_case(y) && c == z,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: &str = "https://git.example.com:8443";
    const LOGIN: &str = "logins:\n- url: https://git.example.com:8443/\n  token: fixture-pat\n";

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let serial = NEXT.fetch_add(1, Ordering::Relaxed);
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = env::temp_dir().join(format!(
                "diffreview-tea-{}-{nonce}-{serial}",
                std::process::id()
            ));
            fs::create_dir(&root).unwrap();
            Self(root)
        }

        fn write(&self, path: &str, text: &str) {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }

        fn token(&self) -> Option<String> {
            token_for_home(HOST, Some(&self.0.join("xdg")), Some(&self.0))
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn loads_matching_https_logins_from_xdg_and_prefers_the_default() {
        let fixture = Fixture::new();
        let primary = "xdg/tea/config.yml";
        fixture.write(primary, LOGIN);
        assert_eq!(fixture.token().as_deref(), Some("fixture-pat"));

        fixture.write(
            primary,
            &format!("{LOGIN}- url: {HOST}\n  default: true\n  token: default-pat\n"),
        );
        assert_eq!(fixture.token().as_deref(), Some("default-pat"));
    }

    #[test]
    fn falls_back_to_the_legacy_config_when_xdg_config_is_missing() {
        let fixture = Fixture::new();
        fixture.write(".tea/tea.yml", LOGIN);
        assert_eq!(fixture.token().as_deref(), Some("fixture-pat"));
    }

    #[test]
    fn uses_tea_home_expansion_for_a_custom_xdg_config() {
        let fixture = Fixture::new();
        fixture.write("custom/tea/config.yml", LOGIN);
        let paths: &[&str] = if cfg!(windows) {
            &["%USERPROFILE%/custom"]
        } else {
            &["~/custom", "$HOME/custom"]
        };
        for path in paths {
            assert_eq!(
                token_for_home(HOST, Some(Path::new(path)), Some(&fixture.0)).as_deref(),
                Some("fixture-pat")
            );
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn loads_tea_from_the_platform_config_home_without_xdg() {
        let fixture = Fixture::new();
        let dir = if cfg!(target_os = "macos") {
            "Library/Application Support"
        } else {
            ".config"
        };
        fixture.write(&format!("{dir}/tea/config.yml"), LOGIN);
        assert_eq!(
            token_for_home(HOST, None, Some(&fixture.0)).as_deref(),
            Some("fixture-pat")
        );
    }

    #[test]
    fn ignores_unusable_credentials() {
        let fixture = Fixture::new();
        for yaml in [
            "logins: [unclosed",
            "logins:\n- url: https://git.example.com:8443\n  auth_method: oauth\n  token: oauth-pat\n",
            "logins:\n- url: http://git.example.com:8443\n  token: wrong-scheme\n",
            "logins:\n- url: https://git.example.com:443\n  token: wrong-port\n",
            "logins:\n- url: https://git.example.com.example.net:8443\n  token: wrong-host\n",
        ] {
            fixture.write("xdg/tea/config.yml", yaml);
            assert_eq!(fixture.token(), None, "{yaml}");
        }
    }

    #[test]
    fn matches_full_http_origins_only() {
        let target = "https://git.example.com".parse().unwrap();
        for (login, matches) in [
            ("https://GIT.example.com:443/", true),
            ("https://git.example.com:8443/", false),
            ("https://git.example.com.example.net/", false),
            ("http://git.example.com:443/", false),
            ("https://user@git.example.com/", false),
            ("https://git.example.com:65536/", false),
        ] {
            assert_eq!(
                same_origin(&target, &login.parse().unwrap()),
                matches,
                "{login}"
            );
        }
    }
}
