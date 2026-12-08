//! The built-in HTML user-agent style sheet.

pub const UA_STYLESHEET: &str = r#"
html { color: canvastext }
html, body, address, blockquote, center, div, figure, figcaption, footer, form,
header, hr, legend, listing, main, p, plaintext, pre, xmp, article, aside, h1,
h2, h3, h4, h5, h6, hgroup, nav, section, details, summary, dialog, fieldset,
ol, ul, menu, dir, dl, dt, dd, optgroup, option, search { display: block }

head, link, meta, script, style, title, template, base, noscript, area,
datalist, param, source, track, [hidden], input[type=hidden i],
dialog:not([open]) { display: none }

body { margin: 8px }
p, dl { margin: 1em 0 }
blockquote, figure { margin: 1em 40px }
h1 { font-size: 2em; margin: 0.67em 0; font-weight: bold }
h2 { font-size: 1.5em; margin: 0.83em 0; font-weight: bold }
h3 { font-size: 1.17em; margin: 1em 0; font-weight: bold }
h4 { margin: 1.33em 0; font-weight: bold }
h5 { font-size: 0.83em; margin: 1.67em 0; font-weight: bold }
h6 { font-size: 0.67em; margin: 2.33em 0; font-weight: bold }

ol, ul, menu { counter-reset: list-item }
ul, ol, menu, dir { margin: 1em 0; padding-left: 40px }
ul, menu, dir { list-style-type: disc }
ol { list-style-type: decimal }
ul ul, ol ul { list-style-type: circle }
ul ul ul, ul ol ul, ol ul ul, ol ol ul { list-style-type: square }
ul ul, ul ol, ol ul, ol ol { margin-top: 0; margin-bottom: 0 }
li { display: list-item }
dd { margin-left: 40px }

pre, listing, xmp, plaintext { white-space: pre; font-family: monospace; margin: 1em 0 }
textarea { white-space: pre-wrap; font-family: monospace }
code, kbd, samp, tt { font-family: monospace }
pre, code, kbd, samp, tt { text-autospace: no-autospace }
nobr { white-space: nowrap }
b, strong, th { font-weight: bold }
i, em, cite, var, dfn, address { font-style: italic }
u, ins { text-decoration: underline }
s, strike, del { text-decoration: line-through }
abbr[title] { text-decoration: underline }
small { font-size: smaller }
big { font-size: larger }
sub { vertical-align: sub; font-size: smaller }
sup { vertical-align: super; font-size: smaller }
mark { background-color: mark; color: marktext }
center { text-align: center }
q::before { content: "\201C" }
q::after { content: "\201D" }

a:any-link { color: linktext; text-decoration: underline; cursor: pointer }
a:visited { color: visitedtext }

hr { border: 1px solid gray; margin: 0.5em auto; overflow: hidden }

table { display: table; box-sizing: border-box; border-spacing: 2px }
thead { display: table-header-group }
tbody { display: table-row-group }
tfoot { display: table-footer-group }
tr { display: table-row }
td, th { display: table-cell; padding: 1px }
thead, tbody, tfoot, table > tr { vertical-align: middle }
tr, td, th { vertical-align: inherit }
th { text-align: center }
caption { display: table-caption; text-align: center }
colgroup { display: table-column-group }
col { display: table-column }

input, select, button, textarea {
    display: inline-block; font-size: 13.333px; color: fieldtext; line-height: normal;
    text-align: start; text-transform: none; text-indent: 0; white-space: normal;
    font-weight: normal; font-style: normal; cursor: default
}
textarea { white-space: pre-wrap }
input, select, textarea { padding: 1px 2px; border: 2px solid buttonborder; background-color: field }
button, input[type=button i], input[type=submit i], input[type=reset i], input[type=color i] {
    padding: 1px 6px; border: 2px solid buttonborder; text-align: center; color: buttontext;
    background-color: buttonface
}
input[type=checkbox i], input[type=radio i] { margin: 3px 3px 3px 4px; padding: 0; border: 0 }
input[type=checkbox i], input[type=radio i], input[type=range i], input[type=file i],
input[type=image i] { background-color: initial }
/* The focus ring, in the colour of the native faces' focus edge. A control drawn with its native
   face shows focus in that face instead (`outline-style: auto`); an author's `outline` wins. */
input:focus-visible, select:focus-visible, textarea:focus-visible, button:focus-visible {
    outline: auto 2px #1a73e8
}
fieldset { margin: 0 2px; border: 2px solid gray; padding: 0.35em 0.75em 0.625em }
legend { padding: 0 2px }
iframe { border: 2px solid gray }
slot { display: contents }
"#;
