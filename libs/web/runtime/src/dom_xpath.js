(function () {
"use strict";
// XPath 1.0 over the live DOM, with the DOM `XPathEvaluator` interfaces.
// `hooks.document(value)` answers whether a receiver is a Document.
return function (hooks) {
  const DOMException_ = DOMException, MutationObserver_ = MutationObserver, Node_ = Node;
  const HTML_NS = "http://www.w3.org/1999/xhtml", XML_NS = "http://www.w3.org/XML/1998/namespace",
    XMLNS_NS = "http://www.w3.org/2000/xmlns/";
  const getter = (proto, name) => Object.getOwnPropertyDescriptor(proto, name).get;
  const nodeType = getter(Node_.prototype, "nodeType");

  const syntax = what => new DOMException_("Invalid XPath expression: " + what, "SyntaxError");

  // ----- Lexer -----
  const TOKEN = /\s*(?:(\d+(?:\.\d*)?|\.\d+)|("[^"]*"|'[^']*')|(\.\.|::|\/\/|!=|<=|>=|[()\[\]@,\/|+\-=<>.$*])|((?:[^\s()\[\]@,\/|+\-=<>.$*:!"'0-9]|[^\x00-\x7f])(?:[^\s()\[\]@,\/|+=<>$*:!"']|[^\x00-\x7f])*(?::(?!:)(?:\*|[^\s()\[\]@,\/|+=<>$*:!"']+))?))/y;
  function lex(source) {
    const tokens = [];
    TOKEN.lastIndex = 0;
    const end = source.replace(/\s+$/, "").length;
    while (TOKEN.lastIndex < end) {
      const m = TOKEN.exec(source);
      if (!m) throw syntax(source);
      // After an operand, `*` multiplies and a name is an operator (XPath §3.7).
      const last = tokens[tokens.length - 1];
      const operand = last && !(last.type === "op" && !")]...".includes(last.value));
      if (m[1] !== undefined) tokens.push({ type: "number", value: Number(m[1]) });
      else if (m[2] !== undefined) tokens.push({ type: "literal", value: m[2].slice(1, -1) });
      else if (m[3] !== undefined) {
        if (m[3] === "*" && !operand) tokens.push({ type: "name", value: "*" });
        else tokens.push({ type: "op", value: m[3] });
      } else if (operand && (m[4] === "and" || m[4] === "or" || m[4] === "mod" || m[4] === "div")) {
        tokens.push({ type: "op", value: m[4] });
      } else tokens.push({ type: "name", value: m[4] });
    }
    return tokens;
  }

  // ----- Parser -----
  const AXES = ["ancestor", "ancestor-or-self", "attribute", "child", "descendant", "descendant-or-self",
    "following", "following-sibling", "namespace", "parent", "preceding", "preceding-sibling", "self"];
  const NODE_TYPES = ["node", "text", "comment", "processing-instruction"];
  const BINARY = [["or"], ["and"], ["=", "!="], ["<", "<=", ">", ">="], ["+", "-"], ["*", "div", "mod"]];

  function parse(source, resolve) {
    const tokens = lex(source);
    let at = 0;
    const peek = (k = 0) => tokens[at + k];
    const isOp = (value, k = 0) => peek(k) !== undefined && peek(k).type === "op" && peek(k).value === value;
    const take = value => { if (!isOp(value)) return false; at++; return true; };
    const expect = value => { if (!take(value)) throw syntax(source); };
    const namespaceOf = prefix => {
      if (prefix === "xml") return XML_NS;
      const uri = resolve(prefix);
      if (uri === null || uri === undefined || uri === "")
        throw new DOMException_("Unknown namespace prefix " + prefix, "NamespaceError");
      return String(uri);
    };

    function expression(level = 0) {
      if (level === BINARY.length) return unary();
      let left = expression(level + 1);
      while (peek() && peek().type === "op" && BINARY[level].includes(peek().value)) {
        const op = tokens[at++].value;
        left = { kind: "binary", op, left, right: expression(level + 1) };
      }
      return left;
    }
    function unary() {
      if (take("-")) return { kind: "negate", value: unary() };
      let left = path();
      while (take("|")) left = { kind: "union", left, right: path() };
      return left;
    }
    function startsPrimary() {
      const t = peek();
      if (!t) return false;
      if (t.type === "number" || t.type === "literal") return true;
      if (t.type === "op") return t.value === "(" || t.value === "$";
      return isOp("(", 1) && !NODE_TYPES.includes(t.value);
    }
    function path() {
      if (!startsPrimary()) {
        if (take("/")) return { kind: "path", root: true, steps: startsStep() ? relative() : [] };
        if (take("//")) return { kind: "path", root: true, steps: [anyDescendant(), ...relative()] };
        return { kind: "path", root: false, steps: relative() };
      }
      let node = primary();
      const predicates = [];
      while (isOp("[")) predicates.push(predicate());
      if (predicates.length) node = { kind: "filter", value: node, predicates };
      if (take("/")) return { kind: "path", start: node, steps: relative() };
      if (take("//")) return { kind: "path", start: node, steps: [anyDescendant(), ...relative()] };
      return node;
    }
    function primary() {
      const t = tokens[at++];
      if (t.type === "number" || t.type === "literal") return { kind: "value", value: t.value };
      if (t.value === "$") throw syntax("variables are not defined");
      if (t.value === "(") { const e = expression(); expect(")"); return e; }
      const fn = FUNCTIONS.get(t.value);
      if (!fn) throw syntax("unknown function " + t.value);
      expect("(");
      const args = [];
      if (!take(")")) {
        do args.push(expression()); while (take(","));
        expect(")");
      }
      if (args.length < fn[0] || args.length > fn[1]) throw syntax("wrong argument count for " + t.value);
      return { kind: "call", fn: fn[2], args };
    }
    const anyDescendant = () => ({ axis: "descendant-or-self", test: { type: "node" }, predicates: [] });
    function startsStep() {
      const t = peek();
      return t !== undefined && (t.type === "name" || (t.type === "op" && (t.value === "@" || t.value === "." || t.value === "..")));
    }
    function relative() {
      const steps = [step()];
      for (;;) {
        if (take("/")) steps.push(step());
        else if (take("//")) steps.push(anyDescendant(), step());
        else return steps;
      }
    }
    function step() {
      if (take(".")) return { axis: "self", test: { type: "node" }, predicates: [] };
      if (take("..")) return { axis: "parent", test: { type: "node" }, predicates: [] };
      let axis = "child";
      if (take("@")) axis = "attribute";
      else if (peek() && peek().type === "name" && isOp("::", 1)) {
        axis = tokens[at].value;
        if (!AXES.includes(axis)) throw syntax("unknown axis " + axis);
        at += 2;
      }
      const t = tokens[at++];
      if (!t || t.type !== "name") throw syntax(source);
      let test;
      if (NODE_TYPES.includes(t.value) && take("(")) {
        test = { type: t.value };
        if (t.value === "processing-instruction" && peek() && peek().type === "literal") test.target = tokens[at++].value;
        expect(")");
      } else {
        const colon = t.value.indexOf(":");
        const prefix = colon < 0 ? null : t.value.slice(0, colon);
        const local = colon < 0 ? t.value : t.value.slice(colon + 1);
        test = { type: "name", local, uri: prefix === null ? null : namespaceOf(prefix) };
      }
      const predicates = [];
      while (isOp("[")) predicates.push(predicate());
      return { axis, test, predicates };
    }
    function predicate() {
      expect("[");
      const e = expression();
      expect("]");
      return e;
    }
    const tree = expression();
    if (at !== tokens.length) throw syntax(source);
    return tree;
  }

  // ----- The data model -----
  const ATTRIBUTE = 2, TEXT = 3, CDATA = 4, PI = 7, COMMENT = 8, DOCUMENT = 9, ELEMENT = 1, DOCTYPE = 10;
  const parentOf = n => n.nodeType === ATTRIBUTE ? n.ownerElement : n.parentNode;
  function rootOf(n) {
    for (let p = parentOf(n); p; p = parentOf(p)) n = p;
    return n;
  }
  function stringValue(n) {
    switch (n.nodeType) {
      case ELEMENT: case DOCUMENT: case 11: {
        let out = "";
        for (let c = n.firstChild; c; c = c.nextSibling) {
          if (c.nodeType === TEXT || c.nodeType === CDATA) out += c.data;
          else if (c.nodeType === ELEMENT) out += stringValue(c);
        }
        return out;
      }
      case ATTRIBUTE: return n.value;
      default: return n.data === undefined ? "" : n.data;
    }
  }
  // Document order: an element, then its attributes, then its children.
  function compare(a, b) {
    if (a === b) return 0;
    // A detached attribute shares no tree with other nodes: it sorts last.
    const loose = n => n.nodeType === ATTRIBUTE && !n.ownerElement;
    if (loose(a) || loose(b)) return loose(a) - loose(b);
    const ea = a.nodeType === ATTRIBUTE ? a.ownerElement : a, eb = b.nodeType === ATTRIBUTE ? b.ownerElement : b;
    if (ea === eb) {
      if (a === ea) return -1;
      if (b === eb) return 1;
      const list = Array.from(ea.attributes);
      return list.indexOf(a) - list.indexOf(b);
    }
    const position = ea.compareDocumentPosition(eb);
    if (position & 8 && a !== ea) return -1;
    if (position & 16 && b !== eb) return 1;
    return position & 4 ? -1 : 1;
  }
  const ordered = nodes => Array.from(new Set(nodes)).sort(compare);

  function descendants(n, out) {
    for (let c = n.firstChild; c; c = c.nextSibling) {
      if (c.nodeType !== DOCTYPE) out.push(c);
      descendants(c, out);
    }
    return out;
  }
  // Nodes of an axis, nearest first, which is the order `position()` counts in.
  function axisNodes(axis, n) {
    const out = [];
    switch (axis) {
      case "self": out.push(n); break;
      case "child":
        if (n.nodeType !== ATTRIBUTE) for (let c = n.firstChild; c; c = c.nextSibling) if (c.nodeType !== DOCTYPE) out.push(c);
        break;
      case "descendant": if (n.nodeType !== ATTRIBUTE) descendants(n, out); break;
      case "descendant-or-self": out.push(n); if (n.nodeType !== ATTRIBUTE) descendants(n, out); break;
      case "parent": { const p = parentOf(n); if (p) out.push(p); break; }
      case "ancestor": case "ancestor-or-self":
        for (let p = axis === "ancestor" ? parentOf(n) : n; p; p = parentOf(p)) out.push(p);
        break;
      case "following-sibling":
        if (n.nodeType !== ATTRIBUTE) for (let s = n.nextSibling; s; s = s.nextSibling) if (s.nodeType !== DOCTYPE) out.push(s);
        break;
      case "preceding-sibling":
        if (n.nodeType !== ATTRIBUTE) for (let s = n.previousSibling; s; s = s.previousSibling) if (s.nodeType !== DOCTYPE) out.push(s);
        break;
      case "following": {
        if (n.nodeType === ATTRIBUTE) { if (!n.ownerElement) break; descendants(n.ownerElement, out); n = n.ownerElement; }
        for (let p = n; p; p = p.parentNode)
          for (let s = p.nextSibling; s; s = s.nextSibling) if (s.nodeType !== DOCTYPE) { out.push(s); descendants(s, out); }
        break;
      }
      case "preceding": {
        for (let p = n.nodeType === ATTRIBUTE ? n.ownerElement : n; p; p = p.parentNode)
          for (let s = p.previousSibling; s; s = s.previousSibling) if (s.nodeType !== DOCTYPE) {
            const tree = descendants(s, [s]);
            for (let i = tree.length - 1; i >= 0; i--) out.push(tree[i]);
          }
        break;
      }
      case "attribute":
        if (n.nodeType === ELEMENT) for (const a of Array.from(n.attributes)) if (a.namespaceURI !== XMLNS_NS) out.push(a);
        break;
    }
    return out;
  }
  function matches(n, test, axis, html) {
    switch (test.type) {
      case "node": return true;
      case "text": return n.nodeType === TEXT || n.nodeType === CDATA;
      case "comment": return n.nodeType === COMMENT;
      case "processing-instruction": return n.nodeType === PI && (test.target === undefined || n.target === test.target);
    }
    if (n.nodeType !== (axis === "attribute" ? ATTRIBUTE : ELEMENT)) return false;
    if (test.local === "*") return test.uri === null || n.namespaceURI === test.uri;
    if (test.uri !== null) return n.localName === test.local && n.namespaceURI === test.uri;
    // HTML §"Interactions with XPath": in HTML documents an unprefixed name
    // names HTML elements, ASCII case-insensitively.
    if (html && axis !== "attribute" && n.namespaceURI === HTML_NS) return n.localName === test.local.toLowerCase();
    if (html && axis !== "attribute") return n.namespaceURI === null && n.localName === test.local;
    return n.localName === test.local && n.namespaceURI === null;
  }

  // ----- Evaluation -----
  const isSet = Array.isArray;
  const toString = v => isSet(v) ? (v.length ? stringValue(v[0]) : "")
    : typeof v === "number" ? (v === 0 ? "0" : String(v)) : String(v);
  const toNumber = v => {
    if (typeof v === "number") return v;
    if (typeof v === "boolean") return v ? 1 : 0;
    const s = toString(v).trim();
    return /^-?(\d+(\.\d*)?|\.\d+)$/.test(s) ? Number(s) : NaN;
  };
  const toBoolean = v => isSet(v) ? v.length > 0 : typeof v === "number" ? v !== 0 && v === v : !!v;

  function equality(op, a, b) {
    const test = op === "=" ? (x, y) => x === y : op === "!=" ? (x, y) => x !== y
      : op === "<" ? (x, y) => x < y : op === "<=" ? (x, y) => x <= y
      : op === ">" ? (x, y) => x > y : (x, y) => x >= y;
    const relational = op !== "=" && op !== "!=";
    if (isSet(a) && isSet(b)) {
      const right = b.map(stringValue);
      return a.some(n => {
        const left = stringValue(n);
        return right.some(r => relational ? test(toNumber(left), toNumber(r)) : test(left, r));
      });
    }
    if (isSet(a) || isSet(b)) {
      const set = isSet(a) ? a : b, other = isSet(a) ? b : a;
      const run = (x, y) => isSet(a) ? test(x, y) : test(y, x);
      if (typeof other === "boolean") {
        const s = toBoolean(set);
        return relational ? run(Number(s), Number(other)) : run(s, other);
      }
      return set.some(n => relational || typeof other === "number"
        ? run(toNumber(stringValue(n)), toNumber(other)) : run(stringValue(n), other));
    }
    if (relational) return test(toNumber(a), toNumber(b));
    if (typeof a === "boolean" || typeof b === "boolean") return test(toBoolean(a), toBoolean(b));
    if (typeof a === "number" || typeof b === "number") return test(toNumber(a), toNumber(b));
    return test(a, b);
  }
  const nodeSet = v => {
    if (!isSet(v)) throw new TypeError("The XPath expression does not select a node-set");
    return v;
  };

  function filter(nodes, predicates, context) {
    for (const predicate of predicates) {
      const size = nodes.length;
      nodes = nodes.filter((node, i) => {
        const v = evaluate(predicate, { node, position: i + 1, size, html: context.html });
        return typeof v === "number" ? v === i + 1 : toBoolean(v);
      });
    }
    return nodes;
  }
  function evaluate(e, context) {
    switch (e.kind) {
      case "value": return e.value;
      case "negate": return -toNumber(evaluate(e.value, context));
      case "union": return ordered(nodeSet(evaluate(e.left, context)).concat(nodeSet(evaluate(e.right, context))));
      case "call": return e.fn(context, e.args.map(a => evaluate(a, context)));
      case "filter": return filter(nodeSet(evaluate(e.value, context)), e.predicates, context);
      case "path": {
        let nodes = e.start ? nodeSet(evaluate(e.start, context)) : [e.root ? rootOf(context.node) : context.node];
        for (const step of e.steps) {
          const next = [];
          for (const node of nodes) {
            const found = axisNodes(step.axis, node).filter(n => matches(n, step.test, step.axis, context.html));
            for (const n of filter(found, step.predicates, context)) next.push(n);
          }
          nodes = ordered(next);
        }
        return nodes;
      }
      case "binary": {
        const { op } = e;
        const left = evaluate(e.left, context);
        if (op === "or") return toBoolean(left) || toBoolean(evaluate(e.right, context));
        if (op === "and") return toBoolean(left) && toBoolean(evaluate(e.right, context));
        const right = evaluate(e.right, context);
        switch (op) {
          case "+": return toNumber(left) + toNumber(right);
          case "-": return toNumber(left) - toNumber(right);
          case "*": return toNumber(left) * toNumber(right);
          case "div": return toNumber(left) / toNumber(right);
          case "mod": return toNumber(left) % toNumber(right);
        }
        return equality(op, left, right);
      }
    }
  }

  // ----- The core function library: [min, max, implementation] -----
  const argument = (context, args) => args.length ? args[0] : [context.node];
  const first = (context, args) => args.length ? nodeSet(args[0])[0] : context.node;
  const named = n => n && (n.nodeType === ELEMENT || n.nodeType === ATTRIBUTE || n.nodeType === PI);
  const space = /[ \t\r\n]+/g;
  const FUNCTIONS = new Map(Object.entries({
    last: [0, 0, c => c.size],
    position: [0, 0, c => c.position],
    count: [1, 1, (c, a) => nodeSet(a[0]).length],
    id: [1, 1, (c, a) => {
      const ids = (isSet(a[0]) ? a[0].map(stringValue).join(" ") : toString(a[0])).split(space).filter(Boolean);
      const doc = c.node.nodeType === DOCUMENT ? c.node : c.node.ownerDocument;
      return ordered(ids.map(id => doc.getElementById(id)).filter(Boolean));
    }],
    "local-name": [0, 1, (c, a) => { const n = first(c, a); return !named(n) ? "" : n.nodeType === PI ? n.target : n.localName; }],
    "namespace-uri": [0, 1, (c, a) => { const n = first(c, a); return named(n) && n.namespaceURI || ""; }],
    name: [0, 1, (c, a) => { const n = first(c, a); return !named(n) ? "" : n.nodeType === PI ? n.target : n.prefix ? n.prefix + ":" + n.localName : n.localName; }],
    string: [0, 1, (c, a) => toString(argument(c, a))],
    concat: [2, Infinity, (c, a) => a.map(toString).join("")],
    "starts-with": [2, 2, (c, a) => toString(a[0]).startsWith(toString(a[1]))],
    contains: [2, 2, (c, a) => toString(a[0]).includes(toString(a[1]))],
    "substring-before": [2, 2, (c, a) => { const s = toString(a[0]), i = s.indexOf(toString(a[1])); return i < 0 ? "" : s.slice(0, i); }],
    "substring-after": [2, 2, (c, a) => { const s = toString(a[0]), t = toString(a[1]), i = s.indexOf(t); return i < 0 ? "" : s.slice(i + t.length); }],
    substring: [2, 3, (c, a) => {
      const s = Array.from(toString(a[0])), from = Math.round(toNumber(a[1]));
      const to = a.length > 2 ? from + Math.round(toNumber(a[2])) : Infinity;
      return s.filter((_, i) => i + 1 >= from && i + 1 < to).join("");
    }],
    "string-length": [0, 1, (c, a) => Array.from(toString(argument(c, a))).length],
    "normalize-space": [0, 1, (c, a) => toString(argument(c, a)).replace(space, " ").replace(/^ | $/g, "")],
    translate: [3, 3, (c, a) => {
      const from = Array.from(toString(a[1])), to = Array.from(toString(a[2]));
      return Array.from(toString(a[0]), ch => { const i = from.indexOf(ch); return i < 0 ? ch : to[i] || ""; }).join("");
    }],
    boolean: [1, 1, (c, a) => toBoolean(a[0])],
    not: [1, 1, (c, a) => !toBoolean(a[0])],
    true: [0, 0, () => true],
    false: [0, 0, () => false],
    lang: [1, 1, (c, a) => {
      const wanted = toString(a[0]).toLowerCase();
      for (let n = c.node; n; n = parentOf(n)) {
        if (n.nodeType !== ELEMENT) continue;
        const lang = n.getAttributeNS(XML_NS, "lang");
        if (lang !== null) return lang.toLowerCase() === wanted || lang.toLowerCase().startsWith(wanted + "-");
      }
      return false;
    }],
    number: [0, 1, (c, a) => toNumber(argument(c, a))],
    sum: [1, 1, (c, a) => nodeSet(a[0]).reduce((total, n) => total + toNumber(stringValue(n)), 0)],
    floor: [1, 1, (c, a) => Math.floor(toNumber(a[0]))],
    ceiling: [1, 1, (c, a) => Math.ceil(toNumber(a[0]))],
    round: [1, 1, (c, a) => Math.round(toNumber(a[0]))],
  }));

  // ----- DOM interfaces -----
  const required = (args, n) => {
    if (args.length < n) throw new TypeError(n + " argument(s) required, but only " + args.length + " present");
  };
  const node = value => { nodeType.call(value); return value; };
  const TYPES = ["ANY_TYPE", "NUMBER_TYPE", "STRING_TYPE", "BOOLEAN_TYPE", "UNORDERED_NODE_ITERATOR_TYPE",
    "ORDERED_NODE_ITERATOR_TYPE", "UNORDERED_NODE_SNAPSHOT_TYPE", "ORDERED_NODE_SNAPSHOT_TYPE",
    "ANY_UNORDERED_NODE_TYPE", "FIRST_ORDERED_NODE_TYPE"];
  let creating = false;
  const illegal = () => { if (!creating) throw new TypeError("Illegal constructor"); };

  let fillResult, fillExpression;
  class XPathResult {
    #type; #value; #observer = null; #changed = false; #next = 0;
    constructor() { illegal(); }
    static { fillResult = (result, value, type, contextNode) => {
      if (type === 0) type = typeof value === "number" ? 1 : typeof value === "string" ? 2 : typeof value === "boolean" ? 3 : 4;
      if (type === 1) value = toNumber(value);
      else if (type === 2) value = toString(value);
      else if (type === 3) value = toBoolean(value);
      else value = nodeSet(value);
      result.#type = type;
      result.#value = value;
      if (type === 4 || type === 5) {
        // An iterator is invalid once the document it walks changes.
        const observer = new MutationObserver_(() => { result.#changed = true; });
        observer.observe(rootOf(contextNode), { subtree: true, childList: true, attributes: true, characterData: true });
        result.#observer = observer;
      }
      return result;
    }; }
    #need(...types) {
      if (!types.includes(this.#type)) throw new TypeError("The XPathResult does not have that type");
      return this.#value;
    }
    get resultType() { return this.#type; }
    get numberValue() { return this.#need(1); }
    get stringValue() { return this.#need(2); }
    get booleanValue() { return this.#need(3); }
    get singleNodeValue() { return this.#need(8, 9)[0] || null; }
    get invalidIteratorState() {
      if (this.#observer && this.#observer.takeRecords().length) this.#changed = true;
      return this.#changed;
    }
    get snapshotLength() { return this.#need(6, 7).length; }
    iterateNext() {
      const nodes = this.#need(4, 5);
      if (this.invalidIteratorState) throw new DOMException_("The document has changed", "InvalidStateError");
      return nodes[this.#next++] || null;
    }
    snapshotItem(index) {
      const nodes = this.#need(6, 7);
      required(arguments, 1);
      return nodes[index >>> 0] || null;
    }
  }
  const create = Class => { creating = true; try { return new Class(); } finally { creating = false; } };

  class XPathExpression {
    #tree;
    constructor() { illegal(); }
    static { fillExpression = (expression, tree) => { expression.#tree = tree; return expression; }; }
    evaluate(contextNode, type = 0, result = null) {
      const tree = this.#tree;
      required(arguments, 1);
      const kind = node(contextNode).nodeType;
      if (kind === DOCTYPE || kind === 11)
        throw new DOMException_("The node cannot be a context node", "NotSupportedError");
      const owner = kind === DOCUMENT ? contextNode : contextNode.ownerDocument;
      const html = owner.contentType === "text/html";
      const value = evaluate(tree, { node: contextNode, position: 1, size: 1, html });
      const wanted = (type >>> 0) & 0xffff;
      if (wanted > 9) throw new DOMException_("Unknown result type", "NotSupportedError");
      return fillResult(create(XPathResult), value, wanted, contextNode);
    }
  }

  function compile(source, resolver) {
    if (resolver !== null && typeof resolver !== "function" && typeof resolver !== "object")
      throw new TypeError("The resolver is not an XPathNSResolver");
    const resolve = prefix => resolver === null ? null
      : typeof resolver === "function" ? resolver(prefix) : resolver.lookupNamespaceURI(prefix);
    return fillExpression(create(XPathExpression), parse(String(source), resolve));
  }
  // The `XPathEvaluatorBase` mixin, on `Document` and `XPathEvaluator`.
  function mixin(proto, check) {
    const members = {
      createExpression(expression, resolver = null) {
        check(this);
        required(arguments, 1);
        return compile(expression, resolver);
      },
      createNSResolver(nodeResolver) {
        check(this);
        required(arguments, 1);
        return node(nodeResolver);
      },
      evaluate(expression, contextNode, resolver = null, type = 0, result = null) {
        check(this);
        required(arguments, 2);
        return compile(expression, resolver).evaluate(contextNode, type, result);
      },
    };
    for (const name of Object.keys(members)) {
      Object.defineProperty(proto, name, { value: members[name], writable: true, enumerable: true, configurable: true });
    }
  }

  const evaluators = new WeakSet();
  class XPathEvaluator {
    constructor() { evaluators.add(this); }
  }
  mixin(XPathEvaluator.prototype, self => { if (!evaluators.has(self)) throw new TypeError("Illegal invocation"); });
  mixin(Document.prototype, self => { if (!hooks.document(self)) throw new TypeError("Illegal invocation"); });

  TYPES.forEach((name, value) => {
    for (const target of [XPathResult, XPathResult.prototype]) Object.defineProperty(target, name, { value, enumerable: true });
  });
  for (const Class of [XPathResult, XPathExpression, XPathEvaluator]) {
    const proto = Class.prototype;
    for (const key of Object.getOwnPropertyNames(proto)) {
      if (key === "constructor") continue;
      const descriptor = Object.getOwnPropertyDescriptor(proto, key);
      descriptor.enumerable = true;
      Object.defineProperty(proto, key, descriptor);
    }
    Object.defineProperty(proto, Symbol.toStringTag, { value: Class.name, configurable: true });
    Object.defineProperty(globalThis, Class.name, { value: Class, writable: true, enumerable: false, configurable: true });
  }
};
})()
