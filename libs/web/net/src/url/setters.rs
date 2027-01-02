//! The `URL` attribute setters of §6.1. Each returns `false` when the standard
//! leaves the URL unchanged because the value is not acceptable.

use super::host::{parse_host, Host};
use super::parser::{encode, port_colon, strip_tab_newline, Encode};
use super::{default_port, special, Url};

fn is_empty_host(host: &Host) -> bool {
    matches!(host, Host::Domain(d) if d.is_empty())
}

impl Url {
    fn cannot_have_credentials_or_port(&self) -> bool {
        self.scheme == "file" || self.host.as_ref().is_none_or(is_empty_host)
    }

    pub fn set_protocol(&mut self, value: &str) -> bool {
        let value = strip_tab_newline(value);
        let scheme = value.split(':').next().unwrap_or("");
        if !scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            || !scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b))
        {
            return false;
        }
        let scheme = scheme.to_ascii_lowercase();
        if special(&scheme) != self.is_special()
            || (scheme == "file"
                && (!self.username.is_empty() || !self.password.is_empty() || self.port.is_some()))
            || (self.scheme == "file"
                && self.host.as_ref().is_some_and(is_empty_host))
        {
            return false;
        }
        self.scheme = scheme.into();
        if self.port == default_port(&self.scheme) {
            self.port = None;
        }
        true
    }

    pub fn set_username(&mut self, value: &str) -> bool {
        if self.cannot_have_credentials_or_port() {
            return false;
        }
        self.username = encode(value, Encode::UserInfo).into();
        true
    }

    pub fn set_password(&mut self, value: &str) -> bool {
        if self.cannot_have_credentials_or_port() {
            return false;
        }
        self.password = encode(value, Encode::UserInfo).into();
        true
    }

    /// The host state with a state override; `value` may carry a port.
    pub fn set_host(&mut self, value: &str) -> bool {
        self.set_host_state(value, false)
    }

    pub fn set_hostname(&mut self, value: &str) -> bool {
        self.set_host_state(value, true)
    }

    fn set_host_state(&mut self, value: &str, hostname_only: bool) -> bool {
        if self.opaque_path {
            return false;
        }
        let value = strip_tab_newline(value);
        let end = value
            .find(|c| matches!(c, '/' | '?' | '#') || (c == '\\' && self.is_special()))
            .unwrap_or(value.len());
        let input = &value[..end];
        if self.scheme == "file" {
            if input.is_empty() {
                self.host = Some(Host::Domain(Default::default()));
                return true;
            }
            return self.set_file_host(input).is_ok();
        }
        let (host, port) = match port_colon(input) {
            Some(_) if hostname_only => return false,
            Some(at) => (&input[..at], Some(&value[at + 1..])),
            None => (input, None),
        };
        if host.is_empty()
            && (self.is_special()
                || port.is_some()
                || !self.username.is_empty()
                || !self.password.is_empty()
                || self.port.is_some())
        {
            return false;
        }
        let Ok(host) = parse_host(host, self.is_special()) else {
            return false;
        };
        self.host = Some(host);
        // The host stands even when the port after it is refused.
        if let Some(port) = port {
            self.port_state(port);
        }
        true
    }

    pub fn set_port(&mut self, value: &str) -> bool {
        if self.cannot_have_credentials_or_port() {
            return false;
        }
        if value.is_empty() {
            self.port = None;
            return true;
        }
        self.port_state(&strip_tab_newline(value))
    }

    /// Leading digits are the port; anything after them is ignored.
    fn port_state(&mut self, input: &str) -> bool {
        let end = input
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(input.len());
        end > 0 && self.set_port_digits(&input[..end]).is_ok()
    }

    pub fn set_pathname(&mut self, value: &str) -> bool {
        if self.opaque_path {
            return false;
        }
        let value = strip_tab_newline(value);
        self.path.clear();
        if self.is_special() {
            self.path_state(value.strip_prefix(['/', '\\']).unwrap_or(&value), true);
        } else if !value.is_empty() {
            self.path_state(value.strip_prefix('/').unwrap_or(&value), true);
        } else if self.host.is_none() {
            self.path.push('/');
        }
        true
    }

    pub fn set_search(&mut self, value: &str) {
        if value.is_empty() {
            self.query = None;
        } else {
            let value = strip_tab_newline(value.strip_prefix('?').unwrap_or(value));
            self.set_parsed_query(&value);
        }
    }

    pub fn set_hash(&mut self, value: &str) {
        if value.is_empty() {
            self.fragment = None;
        } else {
            let value = strip_tab_newline(value.strip_prefix('#').unwrap_or(value));
            self.set_parsed_fragment(&value);
        }
    }

    /// The `URLSearchParams` update steps (§6.2): `query` is already in
    /// `application/x-www-form-urlencoded` form and is not encoded again.
    pub fn set_form_query(&mut self, query: String) {
        self.query = Some(query).filter(|q| !q.is_empty());
    }
}
