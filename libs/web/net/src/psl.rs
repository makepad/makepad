//! Built-in public suffix rules in Public Suffix List text format.
//!
//! Every single-label TLD is a public suffix by the PSL's implicit `*` rule,
//! so only multi-label suffixes are listed: the common ICANN second-level
//! registries and the large multi-tenant hosting suffixes whose subdomains
//! belong to unrelated owners.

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
