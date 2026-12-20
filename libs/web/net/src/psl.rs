//! Built-in public suffix rules in Public Suffix List text format.
//!
//! Every single-label TLD is a public suffix by the PSL's implicit `*` rule,
//! so only multi-label suffixes are listed: the common ICANN second-level
//! registries and the large multi-tenant hosting suffixes whose subdomains
//! belong to unrelated owners.
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::sync::OnceLock;

pub(crate) const BUILTIN_PSL_RULES: &str = "\
// ===BEGIN ICANN DOMAINS===
// uk
co.uk
org.uk
ac.uk
gov.uk
me.uk
ltd.uk
plc.uk
net.uk
nhs.uk
police.uk
sch.uk
// au
com.au
net.au
org.au
edu.au
gov.au
asn.au
id.au
// jp
co.jp
ne.jp
or.jp
ac.jp
ad.jp
ed.jp
go.jp
gr.jp
lg.jp
// br
com.br
net.br
org.br
gov.br
edu.br
mil.br
// cn
com.cn
net.cn
org.cn
gov.cn
edu.cn
ac.cn
// in
co.in
net.in
org.in
firm.in
gen.in
ind.in
ac.in
edu.in
gov.in
res.in
// kr
co.kr
or.kr
ne.kr
go.kr
ac.kr
re.kr
pe.kr
// nz
co.nz
net.nz
org.nz
ac.nz
govt.nz
school.nz
geek.nz
gen.nz
kiwi.nz
maori.nz
// za
co.za
org.za
net.za
gov.za
ac.za
edu.za
web.za
// mx
com.mx
net.mx
org.mx
gob.mx
edu.mx
// tw
com.tw
net.tw
org.tw
edu.tw
gov.tw
idv.tw
// hk
com.hk
net.hk
org.hk
edu.hk
gov.hk
idv.hk
// sg
com.sg
net.sg
org.sg
edu.sg
gov.sg
// my
com.my
net.my
org.my
edu.my
gov.my
// th
co.th
in.th
ac.th
go.th
or.th
net.th
// id
co.id
or.id
ac.id
go.id
web.id
my.id
net.id
// ph
com.ph
net.ph
org.ph
gov.ph
edu.ph
// vn
com.vn
net.vn
org.vn
edu.vn
gov.vn
// tr
com.tr
net.tr
org.tr
edu.tr
gov.tr
gen.tr
// il
co.il
org.il
net.il
ac.il
gov.il
muni.il
// ar
com.ar
net.ar
org.ar
gob.ar
edu.ar
// cl
gob.cl
gov.cl
mil.cl
// co
com.co
net.co
org.co
edu.co
gov.co
// pe
com.pe
net.pe
org.pe
edu.pe
gob.pe
// ve
com.ve
net.ve
org.ve
co.ve
gob.ve
// ec
com.ec
net.ec
org.ec
edu.ec
gob.ec
// pl
com.pl
net.pl
org.pl
gov.pl
edu.pl
// ua
com.ua
net.ua
org.ua
gov.ua
edu.ua
in.ua
// ru
ac.ru
edu.ru
gov.ru
int.ru
mil.ru
// es
com.es
nom.es
org.es
gob.es
edu.es
// fr
asso.fr
com.fr
gouv.fr
nom.fr
prd.fr
tm.fr
// eg
com.eg
edu.eg
gov.eg
net.eg
org.eg
// sa
com.sa
net.sa
org.sa
gov.sa
edu.sa
// ae
co.ae
net.ae
org.ae
ac.ae
gov.ae
// ng
com.ng
net.ng
org.ng
edu.ng
gov.ng
// ke
co.ke
or.ke
ne.ke
ac.ke
go.ke
// pk
com.pk
net.pk
org.pk
edu.pk
gov.pk
// wildcard registries
*.bd
*.ck
!www.ck
*.fk
*.jm
*.kh
*.mm
*.np
*.pg
*.ye
// ===END ICANN DOMAINS===
// ===BEGIN PRIVATE DOMAINS===
eu.org
github.io
gitlab.io
pages.dev
workers.dev
r2.dev
vercel.app
netlify.app
herokuapp.com
appspot.com
blogspot.com
web.app
firebaseapp.com
googleapis.com
googleusercontent.com
cloudfront.net
s3.amazonaws.com
azurewebsites.net
fly.dev
onrender.com
deno.dev
glitch.me
duckdns.org
// ===END PRIVATE DOMAINS===
";

/// The registrable domain (public suffix plus one label) of `host` under the built-in rules, or
/// `None` for IP addresses, public suffixes and malformed names. `host` is a URL host: lower
/// case, with international names in their `xn--` form. Its trailing dot is kept.
pub fn registrable_domain(host: &str) -> Option<&str> {
    static BUILTIN: OnceLock<SuffixIndex> = OnceLock::new();
    BUILTIN.get_or_init(|| SuffixIndex::from_rules(BUILTIN_PSL_RULES)).registrable(host)
}

/// Public suffix rules as a tree of labels, the last label of a name first. A lookup takes one
/// step per label of the host and allocates nothing.
#[derive(Debug, Default)]
pub(crate) struct SuffixIndex {
    below: BTreeMap<String, SuffixIndex>,
    rule: bool,
    /// `*.name`: every name right below is a public suffix...
    wildcard: bool,
    /// ...except one with its own `!name` rule, which is registrable.
    exception: bool,
}

impl SuffixIndex {
    /// The rules of `text` in Public Suffix List format.
    pub(crate) fn from_rules(text: &str) -> Self {
        let mut root = Self::default();
        for rule in text.lines().filter_map(|line| line.split_whitespace().next()) {
            let name = rule.trim_start_matches('!').trim_start_matches("*.");
            let Ok(name) = crate::url::canonical_domain(name) else { continue };
            let node = name.rsplit('.').fold(&mut root, |node, label| node.below.entry(label.to_owned()).or_default());
            match rule.as_bytes()[0] {
                b'!' => node.exception = true,
                b'*' => node.wildcard = true,
                _ => node.rule = true,
            }
        }
        root
    }

    pub(crate) fn registrable<'a>(&self, host: &'a str) -> Option<&'a str> {
        let name = host.strip_suffix('.').unwrap_or(host);
        if host.starts_with('[') || host.parse::<Ipv4Addr>().is_ok() || name.split('.').any(str::is_empty) {
            return None;
        }
        // Where the name's last one, two, ... labels start. The longest rule wins, and a name
        // without one has a single-label suffix.
        let starts = || name.rmatch_indices('.').map(|(dot, _)| dot + 1).chain([0]);
        let mut suffix_labels = 1;
        let mut node = Some(self);
        let mut end = name.len();
        for (i, start) in starts().enumerate() {
            let Some(parent) = node else { break };
            let here = parent.below.get(&name[start..end]);
            if here.is_some_and(|n| n.exception) {
                return Some(&host[start..]);
            }
            if parent.wildcard || here.is_some_and(|n| n.rule) {
                suffix_labels = i + 1;
            }
            node = here;
            end = start.saturating_sub(1);
        }
        starts().nth(suffix_labels).map(|start| &host[start..])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PublicSuffixList;

    #[test]
    fn the_index_follows_the_longest_rule() {
        let index = SuffixIndex::from_rules("// a comment\ntest\nco.test  trailing words\n*.wild.test\n!open.wild.test\nb\u{fc}cher.test\n");
        for (host, registrable) in [
            ("test", None), ("a.test", Some("a.test")), ("b.a.test", Some("a.test")),
            ("co.test", None), ("a.co.test", Some("a.co.test")), ("b.a.co.test", Some("a.co.test")),
            ("wild.test", Some("wild.test")), ("a.wild.test", None), ("b.a.wild.test", Some("b.a.wild.test")),
            ("c.b.a.wild.test", Some("b.a.wild.test")), ("open.wild.test", Some("open.wild.test")),
            ("a.open.wild.test", Some("open.wild.test")), ("a.xn--bcher-kva.test", Some("a.xn--bcher-kva.test")),
            ("xn--bcher-kva.test", None),
            // The default rule `*`, for a name no rule mentions.
            ("unlisted", None), ("a.unlisted", Some("a.unlisted")), ("b.a.unlisted", Some("a.unlisted")),
            // A trailing dot stays. Labels match whole.
            ("a.co.test.", Some("a.co.test.")), ("co.test.", None), ("xco.test", Some("xco.test")),
            ("", None), (".", None), (".test", None), ("a..test", None), ("127.0.0.1", None), ("[::1]", None),
        ] {
            assert_eq!(index.registrable(host), registrable, "{host:?}");
        }
    }

    /// `origin.rs` reads the same rules into a set of strings. Both must divide names alike.
    #[test]
    fn the_index_agrees_with_the_rule_set_on_every_built_in_rule() {
        let list = PublicSuffixList::default();
        let mut rules = 0;
        for rule in BUILTIN_PSL_RULES.lines().filter(|line| !line.is_empty() && !line.starts_with("//")) {
            rules += 1;
            let name = rule.trim_start_matches('!').trim_start_matches("*.");
            let parent = name.split_once('.').map_or(name, |(_, parent)| parent);
            for host in [name.to_owned(), parent.to_owned(), format!("a.{name}"), format!("b.a.{name}"), format!("c.b.a.{name}"),
                format!("a.{parent}"), format!("x{name}"), format!("a.{name}."), format!("{name}.")]
            {
                assert_eq!(registrable_domain(&host), list.registrable(&host), "{host:?} under {rule:?}");
            }
            let own = format!("shop.{name}");
            match rule.as_bytes()[0] {
                b'!' => assert_eq!(registrable_domain(&own), Some(name)),
                b'*' => assert_eq!(registrable_domain(&own), None),
                _ => assert_eq!(registrable_domain(&own), Some(own.as_str())),
            }
        }
        assert!(rules > 200, "only {rules} built-in rules");
    }
}
