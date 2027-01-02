// Reads JSON into a tree of values.
enum Json {
    Null,
    Bool(bool),
    Number(f64),
    Text(Vec<u8>),
    List(Vec<Json>),
    Object(Vec<(Vec<u8>, Json)>),
}

struct Reader {
    s: Vec<u8>,
    i: usize,
}

impl Reader {
    fn space(&mut self) {
        while self.i < self.s.len() && (self.s[self.i] == b' ' || self.s[self.i] == b'\n') {
            self.i += 1;
        }
    }
    fn text(&mut self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        self.i += 1;
        while self.s[self.i] != b'"' {
            if self.s[self.i] == b'\\' {
                self.i += 1;
            }
            out.push(self.s[self.i]);
            self.i += 1;
        }
        self.i += 1;
        out
    }
    fn number(&mut self) -> f64 {
        let neg = self.s[self.i] == b'-';
        if neg {
            self.i += 1;
        }
        let mut n: f64 = 0.0;
        let mut scale: f64 = 1.0;
        let mut point = false;
        while self.i < self.s.len() {
            let c = self.s[self.i];
            if c == b'.' {
                point = true;
            } else if c.is_ascii_digit() {
                n = n * 10.0 + (c - b'0') as f64;
                if point {
                    scale = scale * 10.0;
                }
            } else {
                break;
            }
            self.i += 1;
        }
        if neg { -n / scale } else { n / scale }
    }
    fn value(&mut self) -> Json {
        self.space();
        let c = self.s[self.i];
        if c == b'{' {
            let mut out: Vec<(Vec<u8>, Json)> = Vec::new();
            self.i += 1;
            loop {
                self.space();
                let k = self.text();
                self.space();
                self.i += 1;
                let v = self.value();
                out.push((k, v));
                self.space();
                self.i += 1;
                if self.s[self.i - 1] == b'}' {
                    return Json::Object(out);
                }
            }
        }
        if c == b'[' {
            let mut out: Vec<Json> = Vec::new();
            self.i += 1;
            loop {
                let v = self.value();
                out.push(v);
                self.space();
                self.i += 1;
                if self.s[self.i - 1] == b']' {
                    return Json::List(out);
                }
            }
        }
        if c == b'"' {
            return Json::Text(self.text());
        }
        if c == b't' {
            self.i += 4;
            return Json::Bool(true);
        }
        if c == b'f' {
            self.i += 5;
            return Json::Bool(false);
        }
        if c == b'n' {
            self.i += 4;
            return Json::Null;
        }
        Json::Number(self.number())
    }
}

fn weigh(j: &Json) -> f64 {
    match j {
        Json::Null => 1.0,
        Json::Bool(b) => if *b { 2.0 } else { 3.0 },
        Json::Number(n) => *n,
        Json::Text(t) => t.len() as f64,
        Json::List(v) => {
            let mut s: f64 = 0.0;
            for x in v.iter() {
                s += weigh(x);
            }
            s
        }
        Json::Object(v) => {
            let mut s: f64 = 0.0;
            for x in v.iter() {
                s += x.0.len() as f64 + weigh(&x.1);
            }
            s
        }
    }
}

pub fn run() -> String {
    let one = b"{\"name\": \"a \\\"box\\\" here\", \"size\": [12.5, -3, 400.25], \"on\": true, \"off\": false, \"kids\": [{\"id\": 1, \"next\": null}, {\"id\": 22, \"next\": \"x\"}]}".to_vec();
    let mut s: Vec<u8> = Vec::new();
    s.push(b'[');
    for i in 0..2000 {
        if i > 0 {
            s.push(b',');
        }
        for c in one.iter() {
            s.push(*c);
        }
    }
    s.push(b']');
    let mut r = Reader { s, i: 0 };
    let mut sum: f64 = 0.0;
    for _ in 0..5 {
        r.i = 0;
        let j = r.value();
        sum += weigh(&j);
    }
    format!("{}", sum as i64)
}
