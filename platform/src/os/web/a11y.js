// The browser consumes the same semantic tree and action wire format as native adapters.
// The codec, role names, state bits and action bits come from Rust at bridge startup.
const a11yRelationNames = ["labelledby", "describedby", "controls", "flowto", "activedescendant", "errormessage"];
const a11yPositionInterval = 80;

// Keep the last applied CSS box in layout points. Reading inline CSS back can
// lose precision, particularly for children positioned relative to a moving parent.
function setA11yBounds(style, previous, x, y, w, h) {
    if (previous.x !== x) { style.left = `${x}px`; previous.x = x; }
    if (previous.y !== y) { style.top = `${y}px`; previous.y = y; }
    if (previous.w !== w) { style.width = `${w}px`; previous.w = w; }
    if (previous.h !== h) { style.height = `${h}px`; previous.h = h; }
}

function sameIds(a, b) {
    return a === b || (a && b && a.length === b.length && a.every((id, i) => id === b[i]));
}

// Optional, fixed-shape wire records (range and table) contain only numbers.
function sameA11yRecord(a, b) {
    if (a === b) return true;
    if (!a || !b) return false;
    for (const key in a) if (a[key] !== b[key]) return false;
    return true;
}

function sameA11yAttributes(a, b) {
    if (a.role !== b.role || a.name !== b.name || a.description !== b.description
        || a.value !== b.value || a.states !== b.states || a.actions !== b.actions
        || a.role_description !== b.role_description || a.key_shortcut !== b.key_shortcut
        || a.placeholder !== b.placeholder || a.toggle !== b.toggle || a.level !== b.level
        || a.pos_in_set !== b.pos_in_set || a.set_size !== b.set_size || a.live !== b.live
        || a.text?.content !== b.text?.content || !sameIds(a.text?.selection, b.text?.selection)
        || !sameA11yRecord(a.range, b.range) || !sameA11yRecord(a.table, b.table)) return false;
    for (let tag = 0; tag < a11yRelationNames.length; tag++) {
        if (!sameIds(a.relations[tag], b.relations[tag])) return false;
    }
    return true;
}

export class MakepadA11y {
    constructor(app, enabled) {
        this.app = app;
        this.codec = app.msg_class.a11y;
        this.enabled = enabled;
        this.nodes = new Map();
        this.elements = new Map();
        this.parents = new Map();
        this._canvasRect = {};
        this.pendingPositions = new Set();
        this.positionTimer = null;
        this.lastPositionFlush = -Infinity;
        this.focus = 0n;
        this.request = 0n;
        this.syncing = false;
        this.dirtyText = new Set();
        this.pendingEdits = new Map();
        this.rawDownCodes = new Set();
        this.restoreFocus = false;
        this.suppressTextFocus = false;
        this.composing = new Set();
        this.inputState = new WeakMap();
        this.encoder = new TextEncoder();
        this.decoder = new TextDecoder();
        this.window = 0;
        this.layer = document.createElement("div");
        this.layer.dataset.makepadA11y = "";
        this.layer.style.cssText = "position:absolute;pointer-events:none;opacity:0;overflow:hidden;z-index:1000";
        this.layer.hidden = !enabled;
        document.body.appendChild(this.layer);
        this.live = [null, this.liveRegion("polite"), this.liveRegion("assertive")];
        this.checkAtStartup = new URLSearchParams(location.search).get("a11y_selfcheck") === "1";
        window.makepadA11ySelfCheck = () => this.selfCheck();
        window.makepadA11ySetEnabled = enabled => this.setEnabled(Boolean(enabled));
        app.canvas.tabIndex = -1;
        for (const [type, down] of [["keydown", true], ["keyup", false]]) {
            app.canvas.addEventListener(type, event => {
                // With the in-app keyboard the canvas is the only key target, also without the
                // mirror: hardware keys reach the app here (Tab too, when no mirror moves focus).
                if (this.enabled ? event.key !== "Tab" : this.app.use_renderstack_keyboard) this.rawKey(event, down);
            });
        }
        window.addEventListener("focus", () => this.syncFocus());
        window.addEventListener("blur", () => { this.restoreFocus = false; this.rawDownCodes.clear(); });
        document.addEventListener?.("selectionchange", () => {
            if (!this.enabled || this.syncing) return;
            const active = document.activeElement;
            if (this.isSemanticTextElement(active)) this.select(BigInt(active.dataset.a11yId));
        });
        const syncGeometry = () => this.syncGeometry();
        window.addEventListener("resize", syncGeometry);
        window.addEventListener("scroll", syncGeometry, true);
        window.addEventListener("scrollend", () => this.flushPositions(), true);
        window.addEventListener("pagehide", () => this.flushPositions());
        if (typeof ResizeObserver !== "undefined") {
            this.resizeObserver = new ResizeObserver(syncGeometry);
            this.resizeObserver.observe(app.canvas);
        }
        syncGeometry();
    }

    liveRegion(politeness) {
        const el = document.createElement("div");
        el.setAttribute("aria-live", politeness);
        el.setAttribute("aria-atomic", "true");
        this.layer.appendChild(el);
        return el;
    }

    setEnabled(enabled) {
        if (enabled === this.enabled) return;
        this.enabled = enabled;
        this.layer.hidden = !enabled;
        // The legacy IME textarea exists only while the semantic mirror is disabled.
        // With the mirror enabled, text_area is the focused semantic input itself.
        if (enabled) {
            this.syncGeometry();
            const old = this.app.text_area;
            this.app.text_area = null;
            if (old) old.remove();
            this.app.ensure_ime_input?.();
        } else {
            this.app.remove_ime_input?.();
            this.clear();
            this.app.bind_keyboard();
        }
        this.app.to_wasm.ToWasmA11yState({enabled});
        this.app.do_wasm_pump();
    }

    clear() {
        clearTimeout(this.positionTimer);
        this.positionTimer = null;
        this.lastPositionFlush = -Infinity;
        this.pendingPositions.clear();
        for (const el of this.elements.values()) el.remove();
        this.nodes.clear();
        this.elements.clear();
        this.parents.clear();
        this.composing.clear();
        this.dirtyText.clear();
        this.pendingEdits.clear();
        this.rawDownCodes.clear();
        this.suppressTextFocus = false;
        this.restoreFocus = false;
        this.focus = 0n;
        this.app.text_area = null;
        for (const el of this.live.slice(1)) el.replaceChildren();
    }

    // The mirror is laid out as the app's picture and turned onto the canvas with it
    // (WasmWebBrowser.set_display_rotation), so each node's box is where it is drawn.
    syncGeometry() {
        if (!this.enabled) return;
        const r = this.app.canvas.getBoundingClientRect();
        const rotation = this.app.display_rotation || 0;
        const swap = rotation === 90 || rotation === 270;
        setA11yBounds(this.layer.style, this._canvasRect, r.left + window.scrollX,
            r.top + window.scrollY, swap ? r.height : r.width, swap ? r.width : r.height);
        const transform = rotation === 90 ? `translate(${r.width}px, 0px) rotate(90deg)`
            : rotation === 180 ? `translate(${r.width}px, ${r.height}px) rotate(180deg)`
            : rotation === 270 ? `translate(0px, ${r.height}px) rotate(270deg)` : "";
        if (this._canvasRect.transform !== transform) {
            this.layer.style.transformOrigin = transform ? "0 0" : "";
            this.layer.style.transform = transform;
            this._canvasRect.transform = transform;
        }
    }

    has(node, state) {
        const bit = this.codec.states[state];
        return bit !== undefined && (node.states & bit) !== 0n;
    }
    supports(node, action) {
        const bit = this.codec.actions[action];
        return bit !== undefined && (node.actions & bit) !== 0;
    }
    supportsEdit(node) { return this.supports(node, "replace_text") || this.supports(node, "set_value"); }
    isSemanticEditable(node) {
        return Boolean(node && this.isText(node) && !this.has(node, "disabled") && !this.has(node, "read_only") && this.supportsEdit(node));
    }
    isSemanticEditableFocus() { return this.isSemanticEditable(this.nodes.get(this.focus)); }
    // The element that takes text as the app's `text_area`: a field's mirror, never with the
    // in-app keyboard (the canvas takes the keys, and a DOM field would open the browser's).
    textAreaFor(node, el) {
        return !this.app.use_renderstack_keyboard && this.isSemanticEditable(node) ? el : null;
    }
    // Whether Tab stops on a node's mirror. With the in-app keyboard a text field's mirror
    // never takes the focus: the canvas keeps it.
    isTabStop(node) {
        return this.has(node, "focusable") && !this.has(node, "disabled") && !this.has(node, "hidden")
            && !(this.app.use_renderstack_keyboard && this.isText(node));
    }
    usesNativeTextSelection(node) {
        return Boolean(node && this.isText(node) && (this.supportsEdit(node) || this.supports(node, "set_text_selection")));
    }
    isSemanticTextElement(el) {
        if (!el || !el.dataset?.a11yId || !this.layer.contains(el)) return false;
        return this.usesNativeTextSelection(this.nodes.get(BigInt(el.dataset.a11yId)));
    }
    ownsDomFocus() {
        const active = document.activeElement;
        return active === this.app.canvas
            || Boolean(this.app.ime_input && active === this.app.ime_input)
            || Boolean(active && this.layer.contains(active));
    }
    canTakeFocus() {
        if (!document.hasFocus()) return false;
        const active = document.activeElement;
        return !active || active === document.body || active === document.documentElement || this.ownsDomFocus();
    }
    targetFocusElement() {
        const node = this.nodes.get(this.focus), el = this.elements.get(this.focus);
        // The in-app keyboard is the only one: a text field's focus stays on the canvas, so the
        // browser never raises its own keyboard, accessory bar or viewport resize.
        if (this.app.use_renderstack_keyboard) return el && !this.isText(node) ? el : this.app.canvas;
        if (el && this.isSemanticEditable(node)) return el;
        if (this.app.key_focus_takes_text === true && this.app.ime_input) return this.app.ime_input;
        return el || this.app.canvas;
    }
    containsPoint(node, point) {
        if (!node || !point) return false;
        const b = node.bounds;
        return b.w > 0 && b.h > 0 && point.x >= b.x && point.x <= b.x + b.w && point.y >= b.y && point.y <= b.y + b.h;
    }
    nodeDepth(id) {
        let d = 0, cur = this.parents.get(id);
        while (cur !== undefined && d < 64) { d++; cur = this.parents.get(cur); }
        return d;
    }
    hitEditableText(point) {
        if (!point) return null;
        let bestEl = null, bestDepth = -1, bestArea = Infinity;
        for (const [id, node] of this.nodes) {
            if (!this.isSemanticEditable(node) || this.has(node, "hidden") || this.has(node, "offscreen")) continue;
            if (!this.containsPoint(node, point)) continue;
            const el = this.elements.get(id);
            if (!el) continue;
            const depth = this.nodeDepth(id), area = node.bounds.w * node.bounds.h;
            if (depth > bestDepth || (depth === bestDepth && area < bestArea)) {
                bestEl = el; bestDepth = depth; bestArea = area;
            }
        }
        return bestEl;
    }
    focusElement(el) {
        if (!el) return;
        if (document.activeElement === el && document.hasFocus()) return;
        const syncing = this.syncing;
        this.syncing = true;
        try { el.focus({preventScroll: true}); } finally { this.syncing = syncing; }
    }

    isTextFocusTarget(el) {
        if (!el) return false;
        if (el === this.app.ime_input) return true;
        if (!el.dataset?.a11yId || !this.layer.contains(el)) return false;
        return Boolean(this.isText(this.nodes.get(BigInt(el.dataset.a11yId))));
    }
    isFocusSuppressed() {
        return Boolean(this.app.touch_active || this.app.defer_focus_sync);
    }

    isText(node) { return node && (["text_field", "text_area", "search_field", "password_field"].includes(this.codec.roleNames[node.role]) || this.has(node, "editable")); }
    multiline(node) { return this.has(node, "multiline") || this.codec.roleNames[node.role] === "text_area"; }
    tag(node) {
        if (this.isText(node)) return this.multiline(node) ? "textarea" : "input";
        if (this.codec.roles[node.role] === "button") return "button";
        return "div";
    }
    domId(id) { return `makepad-a11y-${this.window}-${id.toString(16)}`; }
    attr(el, name, value) {
        if (value === null || value === undefined || value === "") {
            if (el.hasAttribute(name)) el.removeAttribute(name);
        } else if (el.getAttribute(name) !== String(value)) el.setAttribute(name, String(value));
    }

    create(node) {
        const el = document.createElement(this.tag(node));
        el._mpBounds = {};
        el.id = this.domId(node.id);
        el.dataset.a11yId = node.id.toString();
        el.style.cssText = "position:absolute;box-sizing:border-box;margin:0;padding:0;border:0;pointer-events:none";
        if (el.tagName === "BUTTON") el.type = "button";
        if (this.isText(node)) {
            // Sealed before it is ever in the page: with the in-app keyboard no focus on it,
            // a screen reader's included, opens the browser's keyboard.
            if (this.app.use_renderstack_keyboard) {
                el.readOnly = true;
                el.tabIndex = -1;
                this.attr(el, "inputmode", "none");
            }
            el.autocomplete = "off";
            el.spellcheck = false;
            el.style.resize = "none";
            el.addEventListener("input", () => this.edit(node.id));
            el.addEventListener("compositionstart", () => this.composing.add(node.id));
            el.addEventListener("compositionend", () => {
                this.composing.delete(node.id);
                this.edit(node.id);
            });
            el.addEventListener("select", () => this.select(node.id));
            // Native text selection must not also hit the canvas's window-level pointer handlers.
            for (const type of ["mousedown", "mouseup", "mousemove", "touchstart", "touchmove", "touchend"]) {
                el.addEventListener(type, event => {
                    event.stopPropagation();
                    // A press that began on the canvas can end here, unseen by the window.
                    if (type === "mouseup") this.app.mouse_down_on_canvas = false;
                });
            }
        }
        el.addEventListener("focus", () => {
            if (!this.syncing) this.suppressTextFocus = false;
            this.app.text_area = this.textAreaFor(this.nodes.get(node.id), el);
            if (!this.syncing) this.act(node.id, "focus");
        });
        el.addEventListener("click", event => {
            // Nested semantic nodes must not activate their ancestors too.
            event.stopPropagation();
            if (!this.isText(this.nodes.get(node.id))) {
                event.preventDefault();
                this.activate(node.id);
            }
        });
        el.addEventListener("keydown", event => this.key(node.id, event, true));
        el.addEventListener("keyup", event => this.key(node.id, event, false));
        return el;
    }

    attributes(node, el, previous) {
        const s = name => this.has(node, name), roleName = this.codec.roleNames[node.role];
        const attr = (name, value) => this.attr(el, name, value);
        attr("role", this.codec.roles[node.role]);
        attr("aria-label", node.name);
        attr("aria-description", node.description);
        attr("aria-roledescription", node.role_description);
        attr("aria-keyshortcuts", node.key_shortcut);
        attr("aria-placeholder", node.placeholder);
        attr("aria-valuenow", node.range?.now);
        attr("aria-valuemin", node.range?.min);
        attr("aria-valuemax", node.range?.max);
        attr("aria-valuetext", node.range ? node.value : null);
        const toggle = [null, "false", "true", "mixed"][node.toggle];
        attr("aria-checked", roleName === "toggle_button" ? null : toggle);
        attr("aria-pressed", roleName === "toggle_button" ? (toggle || String(s("pressed"))) : s("pressed") ? "true" : null);
        attr("aria-expanded", s("expanded") || s("collapsed") ? String(s("expanded")) : null);
        attr("aria-selected", s("selectable") || s("selected") ? String(s("selected")) : null);
        for (const [name, state] of [["disabled", "disabled"], ["hidden", "hidden"], ["required", "required"],
            ["busy", "busy"], ["modal", "modal"], ["multiselectable", "multiselectable"],
            ["invalid", "invalid"], ["haspopup", "has_popup"], ["readonly", "read_only"]]) {
            attr(`aria-${name}`, s(state) ? "true" : null);
        }
        attr("aria-level", node.level || null);
        attr("aria-posinset", node.pos_in_set || null);
        attr("aria-setsize", node.set_size || null);
        attr("aria-live", [null, "polite", "assertive"][node.live]);
        attr("aria-orientation", s("vertical") ? "vertical" : s("horizontal") ? "horizontal" : null);
        for (const [tag, name] of a11yRelationNames.entries()) {
            attr(`aria-${name}`, (node.relations[tag] || []).map(id => this.domId(id)).join(" "));
        }
        for (const [name, field] of [["rowcount", "rows"], ["colcount", "cols"], ["rowspan", "row_span"], ["colspan", "col_span"]]) {
            attr(`aria-${name}`, node.table?.[field] || null);
        }
        attr("aria-rowindex", node.table ? node.table.row + 1 : null);
        attr("aria-colindex", node.table ? node.table.col + 1 : null);
        el.tabIndex = this.isTabStop(node) ? 0 : -1;
        if (this.isText(node)) {
            if (el.tagName === "INPUT") el.type = s("protected") || roleName === "password_field" ? "password" : "text";
            // With the in-app keyboard the mirror only describes the field: it never takes text,
            // and a screen reader's focus on it opens no browser keyboard.
            const renderstack = Boolean(this.app.use_renderstack_keyboard);
            el.readOnly = renderstack || s("read_only") || !this.supportsEdit(node);
            attr("inputmode", renderstack ? "none" : null);
            el.disabled = s("disabled");
            el.placeholder = node.placeholder;
            attr("aria-multiline", String(this.multiline(node)));
            attr("enterkeyhint", s("submit_on_enter") ? "send" : null);
            // Canvas pointer input still sets widget focus. Once focused, this is also the IME
            // input and owns native selection, clipboard, mobile keyboard and composition.
            el.style.pointerEvents = !renderstack && this.focus === node.id && this.usesNativeTextSelection(node) ? "auto" : "none";
            const textValue = node.text?.content ?? node.value;
            if (!previous || previous.value !== node.value || previous.text?.content !== node.text?.content
                || previous.text?.selection[0] !== node.text?.selection[0]
                || previous.text?.selection[1] !== node.text?.selection[1]
                || el.value !== textValue) this.syncText(node, el);
        } else if (!node.children.length) {
            // Static text has no ARIA role; it needs actual DOM text to be exposed.
            const text = node.text?.content || node.name || node.value;
            if (el.textContent !== text) el.textContent = text;
        } else if (previous && !previous.children.length) {
            el.textContent = "";
        }
    }

    position(node) {
        const el = this.elements.get(node.id), parent = this.nodes.get(this.parents.get(node.id));
        setA11yBounds(el.style, el._mpBounds, node.bounds.x - (parent?.bounds.x || 0),
            node.bounds.y - (parent?.bounds.y || 0), Math.max(0, node.bounds.w), Math.max(0, node.bounds.h));
    }

    flushPositions() {
        clearTimeout(this.positionTimer);
        this.positionTimer = null;
        if (!this.pendingPositions.size) return;
        this.lastPositionFlush = performance.now();
        for (const id of this.pendingPositions) this.position(this.nodes.get(id));
        this.pendingPositions.clear();
    }

    schedulePositions() {
        if (!this.pendingPositions.size || this.positionTimer !== null) return;
        const delay = this.lastPositionFlush + a11yPositionInterval - performance.now();
        if (delay <= 0) this.flushPositions();
        else this.positionTimer = setTimeout(() => this.flushPositions(), Math.ceil(delay));
    }

    apply(windowId, update) {
        if (!this.enabled) return;
        this.syncing = true;
        try {
            const hadDomFocus = this.ownsDomFocus();
            // clear() drops the pending forced focus; the rebuilt tree still owes it.
            const hadRestoreFocus = this.restoreFocus;
            if (update.full) this.clear();
            this.window = windowId;
            const oldFocus = this.focus;
            this.root = update.root;
            this.focus = update.focus;
            const immediate = new Set(), children = new Set();
            for (const id of update.removed) {
                this.pendingPositions.delete(id);
                this.dirtyText.delete(id);
                const node = this.nodes.get(id);
                for (const child of node?.children || []) if (this.parents.get(child) === id) this.parents.delete(child);
                this.elements.get(id)?.remove();
                this.elements.delete(id);
                this.nodes.delete(id);
                this.parents.delete(id);
                this.composing.delete(id);
            }
            // Finish the data diff before DOM writes: children can precede their parents on the wire.
            for (const node of update.nodes) {
                const previous = this.nodes.get(node.id);
                if (!sameIds(previous?.children, node.children)) {
                    children.add(node.id);
                    for (const id of previous?.children || []) if (this.parents.get(id) === node.id) this.parents.delete(id);
                }
                this.nodes.set(node.id, node);
            }
            for (const id of children) {
                for (const child of this.nodes.get(id).children) this.parents.set(child, id);
            }
            for (const node of update.nodes) {
                let el = this.elements.get(node.id);
                const previous = el?._mpNode;
                if (!previous || !sameA11yAttributes(previous, node)
                    || Boolean(previous.children.length) !== Boolean(node.children.length)) {
                    let oldAttributes = previous;
                    if (!el || el.tagName.toLowerCase() !== this.tag(node)) {
                        const replacement = this.create(node);
                        if (el) { replacement.append(...el.children); el.replaceWith(replacement); }
                        else {
                            const parent = this.parents.get(node.id);
                            if (parent !== undefined) children.add(parent);
                        }
                        el = replacement;
                        this.elements.set(node.id, el);
                        oldAttributes = null;
                        this.pendingPositions.add(node.id);
                    }
                    this.attributes(node, el, oldAttributes);
                    immediate.add(node.id);
                }
                el._mpNode = node;
                if (previous && (previous.bounds.x !== node.bounds.x || previous.bounds.y !== node.bounds.y)) {
                    this.pendingPositions.add(node.id);
                    for (const id of node.children) if (this.nodes.has(id)) this.pendingPositions.add(id);
                }
                if (!previous || previous.bounds.w !== node.bounds.w || previous.bounds.h !== node.bounds.h) {
                    this.pendingPositions.add(node.id);
                }
            }
            for (const id of children) {
                const node = this.nodes.get(id), el = this.elements.get(id);
                if (!node || !el) continue;
                immediate.add(id);
                let next = el.firstElementChild;
                for (const childId of node.children) {
                    const child = this.elements.get(childId);
                    if (!child) continue;
                    if (child !== next) {
                        el.insertBefore(child, next);
                        immediate.add(childId);
                        this.pendingPositions.add(childId);
                    }
                    next = child.nextElementSibling;
                }
                // A child detached from this parent is either moved above or no longer reachable.
                while (next) { const old = next; next = next.nextElementSibling; old.remove(); }
            }
            const root = this.elements.get(this.root);
            if (root && root.parentElement !== this.layer) {
                this.layer.appendChild(root);
                immediate.add(this.root);
                this.pendingPositions.add(this.root);
            }
            if (oldFocus !== this.focus) {
                for (const id of [oldFocus, this.focus]) {
                    immediate.add(id);
                    const node = this.nodes.get(id), el = this.elements.get(id);
                    if (this.usesNativeTextSelection(node)) el.style.pointerEvents = id === this.focus ? "auto" : "none";
                }
            }
            // A reparented or newly focused element needs its ancestors' latest offsets too.
            for (const id of immediate) {
                const parent = this.parents.get(id);
                if (parent !== undefined) immediate.add(parent);
                if (this.pendingPositions.delete(id)) this.position(this.nodes.get(id));
            }
            this.schedulePositions();
            if (!this.isFocusSuppressed()) {
                const forceFocus = hadRestoreFocus || this.restoreFocus;
                if (oldFocus !== this.focus || update.full || forceFocus
                    || (hadDomFocus && document.activeElement !== this.targetFocusElement())) {
                    this.restoreFocus = false;
                    this.syncFocus(forceFocus);
                }
            }

            const announcements = [[], [], []];
            for (const notification of update.notifications) {
                if (notification.tag === 8) announcements[notification.live]?.push(notification.text);
            }
            for (const live of [1, 2]) if (announcements[live].length) this.announce(announcements[live].join("\n"), live);
        } finally { this.syncing = false; }
        if (this.checkAtStartup && this.nodes.size) {
            this.checkAtStartup = false;
            requestAnimationFrame(() => console.log(this.selfCheck()));
        }
    }

    syncFocus(force = false) {
        if (!this.enabled || this.isFocusSuppressed() || (!force && !this.canTakeFocus())) return;
        const node = this.nodes.get(this.focus), el = this.elements.get(this.focus);
        const target = this.targetFocusElement();
        if (this.suppressTextFocus && this.isTextFocusTarget(target)) {
            if (document.activeElement === target) {
                this.app.text_area = this.textAreaFor(node, el);
                return;
            }
            this.app.text_area = null;
            if (this.ownsDomFocus() && document.activeElement !== this.app.canvas) {
                this.focusElement(this.app.canvas);
            }
            return;
        }
        this.app.text_area = this.textAreaFor(node, el);
        this.focusElement(target);
    }

    focusKeyboard(fromUser = false, point = null) {
        if (!this.enabled) return;
        if (this.app.use_renderstack_keyboard) {
            if (fromUser) {
                this.suppressTextFocus = false;
                this.restoreFocus = true;
            } else if (!this.canTakeFocus() || this.isFocusSuppressed()) return;
            this.app.text_area = null;
            this.focusElement(this.targetFocusElement());
            return;
        }
        if (!fromUser) {
            this.syncFocus(false);
            return;
        }
        this.suppressTextFocus = false;
        this.restoreFocus = true;
        let target = null;
        if (this.app.key_focus_takes_text === true) {
            target = this.hitEditableText(point);
            if (!target) {
                const focusedNode = this.nodes.get(this.focus);
                if (this.isSemanticEditable(focusedNode) && (!point || this.containsPoint(focusedNode, point))) {
                    target = this.elements.get(this.focus);
                } else if (this.app.ime_input) {
                    target = this.app.ime_input;
                }
            }
        } else if (this.app.key_focus_takes_text === false && this.isSemanticEditable(this.nodes.get(this.focus))) {
            // Prior semantic editable input lost Rust focus during this gesture before FromWasmA11yUpdate arrived.
            target = this.app.canvas;
        }
        if (!target) target = this.targetFocusElement();
        const targetId = target?.dataset?.a11yId ? BigInt(target.dataset.a11yId) : null;
        this.app.text_area = targetId !== null ? this.textAreaFor(this.nodes.get(targetId), target) : null;
        this.focusElement(target);
    }

    onTouchDragOrCancel() {
        if (!this.enabled) return;
        this.suppressTextFocus = true;
        if (this.app.key_focus_takes_text === false
            && this.isTextFocusTarget(document.activeElement)
            && this.isSemanticEditable(this.nodes.get(this.focus))) {
            this.app.text_area = null;
            this.focusElement(this.app.canvas);
            return;
        }
        this.syncFocus(false);
    }

    onKeyFocusTakesText(takesText) {
        // The in-app keyboard follows the focus itself; no DOM input takes text.
        if (!this.enabled || this.app.use_renderstack_keyboard) return;
        if (!takesText) {
            this.suppressTextFocus = false;
            if (!this.isFocusSuppressed() && this.app.ime_input && document.activeElement === this.app.ime_input) {
                this.syncFocus(this.restoreFocus);
            }
            return;
        }
        if (this.isFocusSuppressed() || this.suppressTextFocus) return;
        if (!this.isSemanticEditableFocus() && this.app.ime_input) {
            if (this.restoreFocus || this.canTakeFocus()) this.focusElement(this.app.ime_input);
        }
    }

    announce(text, live) {
        const el = this.live[live];
        if (!el) return;
        // A new child is an addition even when two consecutive announcements have the same text.
        const message = document.createElement("span");
        message.textContent = text;
        el.replaceChildren(message);
    }

    act(id, name, arg, pump = true) {
        const node = this.nodes.get(id);
        if (!node || this.has(node, "disabled") || !this.supports(node, name)) return;
        const req = ++this.request;
        this.app.to_wasm.ToWasmA11yAction({window: this.window,
            bytes: this.codec.encodeAction(req, id, this.codec.actions[name], arg)});
        if (pump) this.app.do_wasm_pump();
        return req;
    }

    // What activating a node does (Enter, Space, a click): nothing on a node that is no control.
    activation(node) { return ["press", "toggle", "select"].find(name => this.supports(node, name)); }
    activate(id) {
        const node = this.nodes.get(id);
        if (!node) return;
        this.app.resume_audio_from_gesture();
        this.suppressTextFocus = false;
        const action = this.activation(node);
        if (action) this.act(id, action);
    }

    isClipboardChord(event) {
        // A synthetic keydown (autofill) can come without `key`.
        const k = (event.key || "").toLowerCase();
        return (event.ctrlKey || event.metaKey) && !event.altKey && !event.shiftKey && (k === "c" || k === "x" || k === "v");
    }
    enterSubmits(node, event) {
        if (!this.multiline(node)) return true;
        if ((event.ctrlKey || event.metaKey) && !event.altKey && !event.shiftKey) return true;
        return this.has(node, "submit_on_enter") && !event.shiftKey && !event.ctrlKey && !event.metaKey && !event.altKey;
    }
    shouldPreventRawKey(event) {
        // A synthetic keydown (autofill) can come without `key`.
        const k = (event.key || "").toLowerCase();
        if (this.isClipboardChord(event)) return false;
        if (event.ctrlKey || event.metaKey) {
            if (!event.altKey && !event.shiftKey && ["r", "w", "t", "n", "q", "l"].includes(k)) return false;
            if (event.altKey && !event.shiftKey && k === "i") return false;
            if (event.shiftKey && !event.altKey && (k === "i" || k === "j")) return false;
        }
        if (event.key === "F5" || event.key === "F12") return false;
        return true;
    }
    key(id, event, down) {
        event.stopPropagation();
        const node = this.nodes.get(id);
        if (!node || this.has(node, "disabled")) return;
        if (event.key === "Tab" || event.isComposing) return;
        if (!down && this.rawDownCodes.delete(event.keyCode)) {
            this.rawKey(event, false);
            return;
        }
        const text = this.isText(node), modifier = event.ctrlKey || event.metaKey || event.altKey;
        // Enter and Space activate a control. On anything else (a window, a container), and on
        // any node while the pointer is locked (a game's jump), they are the app's keys.
        if (!text && !modifier && ["Enter", " "].includes(event.key) && !document.pointerLockElement
            && this.activation(node)) {
            event.preventDefault();
            if (down && !event.repeat) this.activate(id);
            return;
        }
        if ((!text || ["ArrowUp", "ArrowDown"].includes(event.key)) && !modifier && node.range
            && ["ArrowUp", "ArrowRight", "ArrowDown", "ArrowLeft"].includes(event.key)) {
            event.preventDefault();
            if (down) this.act(id, ["ArrowUp", "ArrowRight"].includes(event.key) ? "increment" : "decrement");
            return;
        }
        if (this.usesNativeTextSelection(node)) {
            const editable = this.isSemanticEditable(node);
            const isUndo = editable && (event.ctrlKey || event.metaKey) && !event.altKey && (event.key || "").toLowerCase() === "z";
            const isSubmit = event.key === "Enter" && this.enterSubmits(node, event);
            if (event.key !== "Escape" && !isSubmit && !isUndo) return;
            if (down) this.dirtyText.add(id);
        }
        this.rawKey(event, down);
    }
    rawKey(event, down) {
        const hardware = down && this.isHardwareKey(event);
        if (hardware && !this.app.physical_keyboard_seen) {
            // The soft keyboard steps aside for a real keyboard (an iPad's, a Bluetooth one).
            this.app.physical_keyboard_seen = true;
            this.app.to_wasm.ToWasmPhysicalKeyboard({connected: true});
        }
        if (down) {
            this.suppressTextFocus = false;
            this.rawDownCodes.add(event.keyCode);
            if (this.shouldPreventRawKey(event)) event.preventDefault();
        } else {
            this.rawDownCodes.delete(event.keyCode);
        }
        const key = {key_code: event.keyCode, char_code: event.charCode, is_repeat: event.repeat,
            time: event.timeStamp / 1000, modifiers: (event.shiftKey ? 1 : 0) | (event.ctrlKey ? 2 : 0)
                | (event.altKey ? 4 : 0) | (event.metaKey ? 8 : 0)};
        this.app.to_wasm[down ? "ToWasmKeyDown" : "ToWasmKeyUp"]({key});
        // No DOM text input exists with the in-app keyboard: a typed character's text comes
        // from its key, after the key itself, as a browser's input event follows its keydown.
        const text = hardware && this.app.key_focus_takes_text === true ? this.hardwareKeyText(event) : null;
        if (text) {
            event.preventDefault();
            this.app.to_wasm.ToWasmTextInput({was_paste: false, replace_last: false, input: text});
        }
        this.app.do_wasm_pump();
    }
    // A key of a real keyboard reaching the canvas while the in-app keyboard is the input path
    // (an IME's composing keys say "Unidentified" or 229 and are not counted).
    isHardwareKey(event) {
        return Boolean(this.app.use_renderstack_keyboard && event.key && event.key !== "Unidentified"
            && event.keyCode !== 229 && !event.isComposing);
    }
    // The text a key types: one printable character, not a shortcut.
    hardwareKeyText(event) {
        if (event.ctrlKey || event.metaKey || event.altKey) return null;
        const key = event.key || "";
        return [...key].length === 1 ? key : null;
    }

    // DOM selection uses UTF-16 code units; the semantic wire uses UTF-8 byte offsets.
    byteOffset(text, offset) { return this.encoder.encode(text.slice(0, offset)).length; }
    charOffset(text, offset) {
        return this.decoder.decode(this.encoder.encode(text).slice(0, offset)).length;
    }
    selection(el) {
        const a = this.byteOffset(el.value, el.selectionStart), b = this.byteOffset(el.value, el.selectionEnd);
        return el.selectionDirection === "backward" ? [b, a] : [a, b];
    }
    syncText(node, el) {
        if (this.composing.has(node.id)) return;
        this.dirtyText.delete(node.id);
        // Writing the app's text and selection is never the user's edit: a browser that
        // reports it at once must not send it back, also outside apply().
        const syncing = this.syncing;
        this.syncing = true;
        try {
            const value = node.text?.content ?? node.value;
            if (el.value !== value) el.value = value;
            if (node.text) {
                const [a, b] = node.text.selection.map(offset => this.charOffset(value, offset));
                if (el.selectionStart !== Math.min(a, b) || el.selectionEnd !== Math.max(a, b)
                    || (a !== b && el.selectionDirection !== (a > b ? "backward" : "forward"))) {
                    el.setSelectionRange(Math.min(a, b), Math.max(a, b), a > b ? "backward" : "forward");
                }
            }
            this.inputState.set(el, {value, selection: this.selection(el)});
        } finally { this.syncing = syncing; }
    }
    syncNodeText(id) {
        const node = this.nodes.get(id), el = this.elements.get(id);
        if (node && el && this.isText(node)) this.syncText(node, el);
    }
    actionDone(req, result) {
        const id = this.pendingEdits.get(req);
        if (id === undefined) return;
        this.pendingEdits.delete(req);
        if (result !== 0 && result !== 1) this.syncNodeText(id);
    }
    afterFrame() {
        if (!this.enabled || !this.dirtyText.size) return;
        for (const id of [...this.dirtyText]) this.syncNodeText(id);
        this.dirtyText.clear();
    }

    edit(id) {
        if (this.syncing || this.composing.has(id)) return;
        const node = this.nodes.get(id), el = this.elements.get(id);
        if (!node || this.has(node, "read_only")) return;
        const old = this.inputState.get(el)?.value ?? node.text?.content ?? node.value;
        if (old === el.value) return;
        const [start, end] = this.selection(el);
        // A browser may emit input immediately after compositionend, before the next draw.
        // Keep only the latest submitted edit, so that event cannot send the same edit twice.
        this.inputState.set(el, {value: el.value, selection: [start, end]});
        // Send both operations in one pump so a redraw cannot overwrite the browser's new caret.
        this.dirtyText.add(id);
        let req;
        if (this.supports(node, "replace_text")) {
            let a = 0, b = old.length, c = el.value.length;
            while (a < b && a < c && old[a] === el.value[a]) a++;
            // Do not split a surrogate pair when a single astral character changes.
            if (a && /[\uD800-\uDBFF]/.test(old[a - 1])) a--;
            while (b > a && c > a && old[b - 1] === el.value[c - 1]) { b--; c--; }
            if (b < old.length && /[\uDC00-\uDFFF]/.test(old[b])) { b++; c++; }
            req = this.act(id, "replace_text", {tag: 4, start: this.byteOffset(old, a),
                end: this.byteOffset(old, b), text: el.value.slice(a, c)}, false);
        } else req = this.act(id, "set_value", {tag: 2, text: el.value}, false);
        if (req !== undefined) this.pendingEdits.set(req, id);
        this.act(id, "set_text_selection", {tag: 3, start, end}, false);
        this.app.do_wasm_pump();
    }
    select(id) {
        if (this.syncing || this.composing.has(id)) return;
        const node = this.nodes.get(id), el = this.elements.get(id);
        const state = this.inputState.get(el);
        if (!node?.text || el.value !== (state?.value ?? node.text.content)) return;
        const [start, end] = this.selection(el);
        const selection = state?.selection ?? node.text.selection;
        if (start !== selection[0] || end !== selection[1]) {
            this.inputState.set(el, {value: el.value, selection: [start, end]});
            this.act(id, "set_text_selection", {tag: 3, start, end});
        }
    }

    selfCheck() {
        if (!this.enabled) return "makepad a11y self-check: disabled";
        this.flushPositions();
        const errors = [], canvas = this.app.canvas.getBoundingClientRect();
        if (!this.nodes.size) errors.push("no semantic tree received");
        const domNodes = this.layer.querySelectorAll("[data-a11y-id]");
        if (domNodes.length !== this.nodes.size) errors.push("DOM/tree node count");
        for (const el of domNodes) {
            if (this.elements.get(BigInt(el.dataset.a11yId)) !== el) errors.push(`${el.id}: unexpected element`);
        }
        for (const [id, node] of this.nodes) {
            const el = this.elements.get(id), label = id.toString(16);
            if (!el || !this.layer.contains(el)) { errors.push(`${label}: missing element`); continue; }
            if ((el.getAttribute("role") || "") !== this.codec.roles[node.role]) errors.push(`${label}: role`);
            if ((el.getAttribute("aria-label") || "") !== node.name) errors.push(`${label}: name`);
            if (el.tabIndex !== (this.isTabStop(node) ? 0 : -1)) errors.push(`${label}: tabindex`);
            // A node's box on the canvas: its bounds, turned with the picture.
            const r = el.getBoundingClientRect();
            const bounds = {x: node.bounds.x, y: node.bounds.y, width: Math.max(0, node.bounds.w), height: Math.max(0, node.bounds.h)};
            const b = this.app.display_rotation ? this.app.logical_to_physical_rect(bounds) : bounds;
            if (Math.abs(r.left - canvas.left - b.x) > 0.5 || Math.abs(r.top - canvas.top - b.y) > 0.5
                || Math.abs(r.width - b.width) > 0.5 || Math.abs(r.height - b.height) > 0.5) errors.push(`${label}: bounds`);
            const parent = this.elements.get(this.parents.get(id)) || this.layer;
            if (el.parentElement !== parent) errors.push(`${label}: parent`);
            if (node.children.some((child, i) => el.children[i] !== this.elements.get(child))) errors.push(`${label}: child order`);
        }
        return `makepad a11y self-check: ${errors.length ? "FAIL" : "PASS"} (${this.nodes.size} nodes)${errors.length ? "\n" + errors.join("\n") : ""}`;
    }
}
