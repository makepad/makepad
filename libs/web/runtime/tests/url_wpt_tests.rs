//! The `URL`, `URLSearchParams` and `<a>` bindings of the URL standard.
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};

fn eval(source: &str) -> String {
    let mut page = PageSession::new(Size::new(400., 200.), RuntimeConfig::default());
    page.handle_command(
        PageCommand::LoadHtml {
            base_url: "https://page.test/dir/".into(),
            html: "<!doctype html><body></body>".into(),
        },
        &mut FixedTextMeasurer,
    );
    page.handle_command(
        PageCommand::EvalJs { id: 1, source: source.into() },
        &mut FixedTextMeasurer,
    )
    .into_iter()
    .find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
            assert!(ok, "{value} while evaluating {source}");
            Some(value)
        }
        _ => None,
    })
    .unwrap()
}

#[test]
fn url_statics_and_construction() {
    assert_eq!(
        eval(r#"
            const thrown = f => { try { f(); return 'none'; } catch (e) { return e.name; } };
            [
                URL.canParse('a', 'https://h/'), URL.canParse('a'), URL.parse('a'),
                URL.parse('b', 'https://h/').href, webkitURL === URL,
                thrown(() => URL.canParse()), thrown(() => URL('https://h/')),
                thrown(() => URLSearchParams()),
            ].join(' ')
        "#),
        "true false  https://h/b true TypeError TypeError TypeError"
    );
}

#[test]
fn search_params_follow_their_url() {
    assert_eq!(
        eval(r#"
            const url = new URL('data:x  ?a=%27#f');
            url.searchParams.append('b', "~ '");
            const seen = [url.href];
            url.searchParams.delete('a'); url.searchParams.delete('b');
            seen.push(url.href);
            const source = new URLSearchParams('k=1');
            source[Symbol.iterator] = function* () { yield ['a', 'b']; };
            seen.push(new URLSearchParams(source).toString());
            seen.push(new URLSearchParams({'\uD835x': '1', y: '2', '\uD83Dx': '3'}).toString());
            seen.join('|')
        "#),
        "data:x %20?a=%27&b=%7E+%27#f|data:x %20#f|a=b|%EF%BF%BDx=3&y=2"
    );
}

#[test]
fn a_lone_delimiter_leaves_an_empty_query_or_fragment() {
    assert_eq!(
        eval(r#"
            const url = new URL('https://h/p?x=1#f');
            url.search = '?'; url.hash = '#';
            const seen = [url.href, url.search + url.hash];
            url.search = ''; url.hash = '';
            seen.push(url.href);
            seen.join(' ')
        "#),
        "https://h/p?#  https://h/p"
    );
}

#[test]
fn anchors_decompose_their_href() {
    assert_eq!(
        eval(r#"
            const a = document.createElement('a');
            a.href = 'http://u:p@h:81/x?q#f';
            const seen = [a.origin, a.username, a.password, a.host, a.pathname, String(a)];
            a.username = 'me'; a.port = '';
            seen.push(a.href);
            a.href = 'http://[';
            seen.push(a.protocol, a.username + a.host, a.href);
            a.host = 'x';
            seen.push(a.getAttribute('href'));
            a.href = 'mailto:x@y';
            a.password = 'no';
            seen.push(a.getAttribute('href'));
            seen.join(' ')
        "#),
        "http://h:81 u p h:81 /x http://u:p@h:81/x?q#f http://me:p@h/x?q#f :  \
         http://[ http://[ mailto:x@y"
    );
}
