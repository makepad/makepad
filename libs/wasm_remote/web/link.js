"use strict";
// The browser's end of a link: reads the link's code, derives its keys, proves that it holds
// the link's secret, and seals the messages after that. `src/{invite,proof}.rs` is the host's
// end, and says what each step is for.

const RemoteLink = (() => {
	const subtle = crypto.subtle;
	const utf8 = new TextEncoder();
	const text = s => utf8.encode(s);
	const hex = bytes => Array.from(bytes, b => b.toString(16).padStart(2, "0")).join("");
	const unhex = s => Uint8Array.from(s.match(/../g), b => parseInt(b, 16));
	const ecdh = {name: "ECDH", namedCurve: "P-256"};
	const ecdsa = {name: "ECDSA", namedCurve: "P-256"};
	const signature = {name: "ECDSA", hash: "SHA-256"};
	const domain = text("makepad wasm remote v1 proof\0");
	const version = Uint8Array.of(0, 2);
	const empty = new Uint8Array(0);
	const partSize = 16000;
	const maxJoined = 16 * 1024 * 1024;

	function join(parts) {
		const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
		let offset = 0;
		for (const part of parts) {
			out.set(part, offset);
			offset += part.length;
		}
		return out;
	}

	const sized = (bytes, len) => bytes instanceof Uint8Array && bytes.length === len;

	function snapshot(bytes) {
		return new Uint8Array(bytes instanceof ArrayBuffer ? bytes.slice(0) : bytes);
	}

	function equal(a, b) {
		if (a.length !== b.length) return false;
		let diff = 0;
		for (let i = 0; i < a.length; i++) diff |= a[i] ^ b[i];
		return diff === 0;
	}

	// FIPS 202. Rho and pi visit the 24 non-origin lanes in a single cycle.
	function permute(a) {
		const c = new BigUint64Array(5);
		const rot = (v, n) => (v << n) | (v >> (64n - n));
		let rc = 1;
		for (let round = 0; round < 24; round++) {
			for (let x = 0; x < 5; x++) c[x] = a[x] ^ a[x+5] ^ a[x+10] ^ a[x+15] ^ a[x+20];
			for (let x = 0; x < 5; x++) {
				const d = c[(x+4)%5] ^ rot(c[(x+1)%5], 1n);
				for (let j = x; j < 25; j += 5) a[j] ^= d;
			}
			let x = 1, y = 0, lane = a[1];
			for (let t = 1; t <= 24; t++) {
				[x, y] = [y, (2*x + 3*y)%5];
				const i = x + 5*y, next = a[i];
				a[i] = rot(lane, BigInt(t*(t+1)/2 % 64));
				lane = next;
			}
			for (let i = 0; i < 25; i += 5) {
				c.set(a.subarray(i, i+5));
				for (let j = 0; j < 5; j++) a[i+j] = c[j] ^ (~c[(j+1)%5] & c[(j+2)%5]);
			}
			for (let j = 0; j < 7; j++) {
				if (rc & 1) a[0] ^= 1n << BigInt((1 << j) - 1);
				rc = ((rc << 1) ^ ((rc >> 7) * 0x71)) & 255;
			}
		}
		c.fill(0n);
	}

	// FIPS 202 uses little-endian lanes. SampleNTT can squeeze as many blocks as it needs.
	function* sponge(rate, pad, parts) {
		const a = new BigUint64Array(25), block = new Uint8Array(rate);
		const view = new DataView(block.buffer);
		const absorb = (i, byte) => { a[i >> 3] ^= BigInt(byte) << BigInt(8*(i&7)); };
		try {
			let pos = 0;
			for (const part of parts) for (const byte of part) {
				absorb(pos++, byte);
				if (pos === rate) { permute(a); pos = 0; }
			}
			absorb(pos, pad);
			absorb(rate-1, 128);
			for (;;) {
				permute(a);
				for (let i = 0; i < rate/8; i++) view.setBigUint64(i*8, a[i], true);
				yield block;
			}
		} finally { a.fill(0n); block.fill(0); }
	}
	function digest(rate, pad, len, ...parts) {
		const out = new Uint8Array(len);
		let pos = 0;
		for (const block of sponge(rate, pad, parts)) {
			out.set(block.subarray(0, len-pos), pos);
			pos += rate;
			if (pos >= len) break;
		}
		return out;
	}
	const H = ek => digest(136, 6, 32, ek);
	const G = (...parts) => digest(72, 6, 64, ...parts);
	const shake = (size, ...parts) => digest(136, 31, size, ...parts);

	// FIPS 203, ordinary (non-Montgomery) residues throughout.
	const q = 3329, poly = () => new Int32Array(256);
	const zeta = Array.from({length: 128}, (_, i) => {
		let z = 1, root = 17;
		for (let bit = 64; bit; bit >>= 1) {
			if (i & bit) z = z*root % q;
			root = root*root % q;
		}
		return z;
	});
	const gamma = zeta.map(z => 17*z*z % q);
	const compress = (x, d) => Math.floor((((x << d) + 1664) * 20642679) / 68719476736) & ((1 << d)-1);
	const decompress = (y, d) => (y*q + (1 << (d-1))) >> d;

	// Each packed coefficient fits in two adjacent bytes at these four widths.
	function unpack(bytes, i, d) {
		const start = i*d, j = start >> 3;
		return ((bytes[j] | (bytes[j+1] << 8)) >>> (start&7)) & ((1 << d)-1);
	}
	function byteEncode(f, d, bytes = new Uint8Array(32*d)) {
		for (let i = 0; i < 256; i++) {
			const start = i*d, j = start >> 3;
			const value = (d === 12 ? f[i] : compress(f[i], d)) << (start&7);
			bytes[j] |= value;
			if ((start&7) + d > 8) bytes[j+1] = value >> 8;
		}
		return bytes;
	}
	function byteDecode(bytes, d) {
		const f = poly();
		for (let i = 0; i < 256; i++) {
			const y = unpack(bytes, i, d);
			f[i] = d === 12 ? y : decompress(y, d);
		}
		return f;
	}

	function transform(f, inverse = false) {
		let root = inverse ? 127 : 1;
		for (let stage = 1; stage <= 7; stage++) {
			const len = 1 << (inverse ? stage : 8-stage);
			for (let start = 0; start < 256; start += 2*len) {
				const z = zeta[root];
				root += inverse ? -1 : 1;
				for (let j = start; j < start+len; j++) {
					const a = f[j], b = f[j+len], t = inverse ? b : z*b % q;
					f[j] = (a+t) % q;
					f[j+len] = inverse ? z*(b+q-a) % q : (a+q-t) % q;
				}
			}
		}
		if (inverse) for (let i = 0; i < 256; i++) f[i] = f[i]*3303 % q;
		return f;
	}

	function mulAdd(out, a, b) {
		for (let i = 0; i < 256; i += 2) {
			out[i] = (out[i] + a[i]*b[i] + gamma[i/2]*a[i+1]*b[i+1]) % q;
			out[i+1] = (out[i+1] + a[i]*b[i+1] + a[i+1]*b[i]) % q;
		}
	}
	function matrix(rho, col, row) {
		const f = poly();
		let n = 0;
		for (const block of sponge(168, 31, [rho, [col, row]])) {
			for (let i = 0; i < 112; i++) {
				const x = unpack(block, i, 12);
				if (x < q) f[n++] = x;
				if (n === 256) return f;
			}
		}
	}
	// Own secret temporaries for one synchronous KEM operation, including its polynomial scratch.
	function withSecrets(work) {
		const buffers = [];
		try {
			return work(bytes => { buffers.push(bytes); return bytes; });
		} finally { for (const bytes of buffers) bytes.fill(0); }
	}
	function noise(seed, nonce, temp) {
		const bytes = temp(shake(128, seed, [nonce])), f = temp(poly());
		for (let i = 0; i < 256; i++) {
			const v = bytes[i >> 1] >> (4*(i&1));
			f[i] = (q + (v&1) + ((v>>1)&1) - ((v>>2)&1) - ((v>>3)&1)) % q;
		}
		return f;
	}
	const three = fn => [fn(0), fn(1), fn(2)];
	const vector = (bytes, d) => three(i => byteDecode(bytes.subarray(32*d*i), d));
	function add(a, b) {
		for (let i = 0; i < 256; i++) a[i] = (a[i]+b[i]) % q;
		return a;
	}
	function encrypt(t, rho, m, r, temp) {
		const y = three(i => transform(noise(r, i, temp))), v = temp(poly());
		const u = three(i => {
			const f = temp(poly());
			y.forEach((p, j) => mulAdd(f, matrix(rho, i, j), p));
			mulAdd(v, t[i], y[i]);
			return byteEncode(add(transform(f, true), noise(r, i+3, temp)), 10);
		});
		add(transform(v, true), noise(r, 6, temp));
		return join([...u, byteEncode(add(v, temp(byteDecode(m, 1))), 4)]);
	}
	const mlkem768 = {
		encaps(ek) {
			if (!sized(ek, 1184)) throw Error("invalid encapsulation key");
			const t = vector(ek, 12);
			if (t.some(p => p.some(x => x >= q))) throw Error("invalid encapsulation key");
			return withSecrets(temp => {
				const m = temp(crypto.getRandomValues(new Uint8Array(32))), kr = temp(G(m, H(ek)));
				return {ct: encrypt(t, ek.subarray(1152), m, kr.subarray(32), temp), ss: kr.slice(0, 32)};
			});
		}
	};

	function parseCode(input) {
		if (typeof input !== "string") return null;
		const code = input.slice(input.lastIndexOf("#") + 1);
		if ((code.length !== 75 && code.length !== 83) || /[^A-Za-z0-9_-]/.test(code)) return null;
		const base64 = code.replace(/-/g, "+").replace(/_/g, "/");
		const raw = atob(base64);
		if (btoa(raw).replace(/=+$/, "") !== base64) return null;
		const bytes = Uint8Array.from(raw, c => c.charCodeAt(0));
		const flags = bytes[1];
		if (bytes[0] !== 3 || flags > 3 || Boolean(flags & 1) !== (bytes.length === 62)) return null;
		function addr(i) {
			const port = bytes[i + 4] * 256 + bytes[i + 5];
			return port ? bytes.subarray(i, i + 4).join(".") + ":" + port : null;
		}
		const address = addr(18), lan = flags & 1 ? addr(24) : null;
		if (!address || ((flags & 1) && !lan)) return null;
		return {secret: bytes.slice(2, 18), public: address, ...(lan ? {lan} : {}),
			knock: Boolean(flags & 2), fingerprint: bytes.slice(-32)};
	}

	const hash = async parts => new Uint8Array(await subtle.digest("SHA-256", join(parts)));
	async function mac(key, parts) {
		return new Uint8Array(await subtle.sign("HMAC", key, join(parts))).subarray(0, 16);
	}

	async function hkdf(ikm, salt, info, length) {
		const key = await subtle.importKey("raw", ikm, "HKDF", false, ["deriveBits"]);
		return new Uint8Array(await subtle.deriveBits({name: "HKDF", hash: "SHA-256", salt, info}, key, length * 8));
	}

	async function derive(secret) {
		if (!sized(secret, 16)) throw new Error("invalid invite secret");
		const salt = text("makepad wasm remote invite v1");
		const field = (name, size) => hkdf(secret, salt, text(name), size);
		const [gate, ufrag, pwd, knockSlot, knockKey] = await Promise.all([
			field("gate", 32), field("ice ufrag", 8), field("ice pwd", 16), field("knock slot", 16), field("knock key", 16),
		]);
		return {gate, ufrag: hex(ufrag), pwd: hex(pwd), knockSlot, knockKey};
	}

	// The device key: this tab's alone. `saved` is what an earlier call gave as `saved`.
	async function makeKey(saved) {
		if (!saved) {
			const pair = await subtle.generateKey(ecdh, true, ["deriveBits"]);
			saved = {pub: hex(new Uint8Array(await subtle.exportKey("raw", pair.publicKey))),
				key: hex(new Uint8Array(await subtle.exportKey("pkcs8", pair.privateKey)))};
		}
		const sign = await subtle.importKey("pkcs8", unhex(saved.key), ecdsa, false, ["sign"]);
		return {sign, pub: unhex(saved.pub), saved};
	}

	function point(p) {
		return sized(p, 65) && p[0] === 4;
	}

	async function exchange(key, pub) {
		const peer = await subtle.importKey("raw", pub, ecdh, false, []);
		return new Uint8Array(await subtle.deriveBits({name: "ECDH", public: peer}, key, 256));
	}

	function direction(id, rawKey, usage) {
		return {id, key: subtle.importKey("raw", rawKey, "AES-GCM", false, [usage]), high: 0, low: 0};
	}

	function nextNonce(dir) {
		if (dir.high > 0xffffffff) throw new Error("exhausted frame counter");
		const iv = new Uint8Array(12), fields = new DataView(iv.buffer);
		fields.setUint32(0, dir.id);
		fields.setUint32(4, dir.high);
		fields.setUint32(8, dir.low);
		if (++dir.low > 0xffffffff) {
			dir.low = 0;
			dir.high++;
		}
		return {name: "AES-GCM", iv};
	}

	class Frames {
		#send;
		#recv;
		#sending = Promise.resolve();
		#receiving = Promise.resolve();
		#closed = false;
		#partial = null;
		#live;
		#close;

		constructor(b2h, h2b, close = () => {}) {
			if (!sized(b2h, 32) || !sized(h2b, 32))
				throw new Error("invalid frame key");
			this.#send = direction(1, b2h, "encrypt");
			this.#recv = direction(2, h2b, "decrypt");
			this.#close = close;
		}

		#refuse() {
			if (!this.#closed) {
				this.#closed = true;
				this.#partial = null;
				this.#close();
			}
			throw new Error("invalid sealed frame");
		}

		// Serialize whole frames in each direction, including callers that overlap during WebCrypto.
		seal(type, flags, rid, payload) {
			const bytes = snapshot(payload);
			const result = this.#sending.then(async () => {
				if (this.#closed || !Number.isInteger(type) || type < 0 || type > 255 ||
					!Number.isInteger(flags) || flags < 0 || flags > 255 ||
					!Number.isInteger(rid) || rid < 0 || rid > 0xffffffff) return this.#refuse();
				const key = await this.#send.key, messages = [];
				let offset = 0;
				do {
					const part = bytes.subarray(offset, offset + partSize);
					offset += part.length;
					const plain = new Uint8Array(6 + part.length);
					plain[0] = type;
					plain[1] = (flags & 0xfe) | Number(offset < bytes.length);
					new DataView(plain.buffer).setUint32(2, rid);
					plain.set(part, 6);
					messages.push(new Uint8Array(await subtle.encrypt(nextNonce(this.#send), key, plain)));
				} while (offset < bytes.length && !this.#closed);
				if (this.#closed) return this.#refuse();
				return messages;
			}).catch(() => this.#refuse());
			this.#sending = result.then(() => {}, () => {});
			return result;
		}

		open(message, onPart) {
			const wire = snapshot(message);
			const result = this.#receiving.then(async () => {
				if (this.#closed || wire.length < 22 || wire.length > partSize + 22) return this.#refuse();
				const key = await this.#recv.key;
				const plain = new Uint8Array(await subtle.decrypt(nextNonce(this.#recv), key, wire));
				if (this.#closed) return this.#refuse();
				const type = plain[0], flags = plain[1], rid = new DataView(plain.buffer).getUint32(2);
				const part = plain.subarray(6), partial = this.#partial;
				if (partial && (partial.type !== type || partial.rid !== rid)) return this.#refuse();
				const size = (partial ? partial.size : 0) + part.length;
				// One frame is joined at a time, and never past this.
				if (size > maxJoined) return this.#refuse();
				if (onPart) onPart(type, rid, size);
				if (partial || (flags & 1)) {
					const frame = partial || {type, rid, size: 0, parts: []};
					if (part.length) frame.parts.push(part);
					frame.size = size;
					this.#partial = frame;
				}
				if (flags & 1) return null;
				const payload = partial ? join(partial.parts) : part;
				this.#partial = null;
				return {type, flags, rid, payload};
			}).catch(() => this.#refuse());
			this.#receiving = result.then(() => {}, () => {});
			return result;
		}

		// A piece of a live message, which may come late or not at all: it carries its counter.
		// Gives {channel, bytes} once the newest message is whole.
		async openLive(message) {
			const wire = new Uint8Array(message), iv = new Uint8Array(12);
			iv[3] = 3;
			iv.set(wire.subarray(0, 8), 4);
			const plain = new Uint8Array(await subtle.decrypt({name: "AES-GCM", iv}, await this.#recv.key, wire.subarray(8)));
			const view = new DataView(plain.buffer), id = view.getUint32(1), index = view.getUint16(5), count = view.getUint16(7);
			if (this.#live && ((id - this.#live.id) | 0) < 0) return null;
			if (this.#live?.id !== id) this.#live = {id, left: count, parts: Array(count)};
			const live = this.#live;
			if (index >= live.parts.length || live.parts[index]) return null;
			live.parts[index] = plain.subarray(9);
			return --live.left ? null : {channel: plain[0], bytes: join(live.parts)};
		}
	}

	async function prove(channel, {gate, fingerprint, key, label}) {
		let deliver, rejectReply;
		const reply = new Promise((resolve, reject) => { deliver = resolve; rejectReply = reject; });
		// The transport can close before asynchronous key setup reaches the reply.
		reply.catch(() => {});
		let waiting = false, failed = false;
		const fail = () => {
			failed = true;
			rejectReply(new Error("channel closed"));
		};
		const incoming = ({data}) => {
			if (!waiting || !(data instanceof ArrayBuffer)) {
				fail();
				channel.close();
				return;
			}
			waiting = false;
			deliver(new Uint8Array(data));
		};
		channel.binaryType = "arraybuffer";
		channel.addEventListener("message", incoming);
		channel.addEventListener("close", fail);
		channel.addEventListener("error", fail);
		try {
			if (!sized(gate, 32) || !sized(fingerprint, 32) || !point(key.pub)) throw new Error("invalid proof parameters");
			const name = text(label);
			if (name.length > 64) throw new Error("device label too long");
			const t0 = await hash([text("makepad wasm remote v1\0"), Uint8Array.of(1), fingerprint]);
			const g = join([Uint8Array.of(1, 1), version, crypto.getRandomValues(new Uint8Array(16))]);
			const gateKey = await subtle.importKey("raw", gate, {name: "HMAC", hash: "SHA-256"}, false, ["sign"]);
			const gateMessage = join([g, await mac(gateKey, [text("b"), t0, g])]);
			if (failed || channel.readyState !== "open") throw new Error("channel closed");
			waiting = true;
			channel.send(gateMessage);
			const msg = await reply;
			if (msg[0] === 4 && msg[1] > 0 && msg.length === 2 + 2 * msg[1])
				throw Object.assign(new Error("version"), {reason: "version"});
			if (msg.length !== 1413 || msg[0] !== 2 || !equal(msg.subarray(1, 3), version))
				throw new Error("invalid host proof");
			const nonce = msg.subarray(3, 19), ephH = msg.subarray(35, 100), hostPub = msg.slice(100, 165);
			const expected = await mac(gateKey, [text("h"), t0, g, version, nonce]);
			if (!equal(msg.subarray(19, 35), expected) ||
				!point(ephH) || !point(hostPub)) throw new Error("invalid host proof");
			const ekH = msg.subarray(165, 1349), sigH = msg.subarray(1349);
			const t1 = await hash([t0, g, version, nonce, ephH, hostPub, ekH]);
			const verify = await subtle.importKey("raw", hostPub, ecdsa, false, ["verify"]);
			if (!(await subtle.verify(signature, verify, sigH, join([domain, t1]))))
				throw new Error("invalid host proof");
			const ephemeral = await subtle.generateKey(ecdh, false, ["deriveBits"]);
			const ephB = new Uint8Array(await subtle.exportKey("raw", ephemeral.publicKey));
			const taggedName = join([Uint8Array.of(name.length), name]);
			const {ct, ss} = mlkem768.encaps(ekH);
			let sig, shared, ikm, okm, frames;
			try {
				const t2 = await hash([t1, ephB, ct, key.pub, taggedName]);
				sig = new Uint8Array(await subtle.sign(signature, key.sign, join([domain, t2])));
				shared = await exchange(ephemeral.privateKey, ephH);
				ikm = join([shared, ss]);
				okm = await hkdf(ikm, empty, join([text("makepad wasm remote v1 keys\0"), t2]), 64);
				frames = new Frames(okm.subarray(0, 32), okm.subarray(32), () => channel.close());
			} finally {
				ss.fill(0); shared?.fill(0); ikm?.fill(0); okm?.fill(0);
			}
			if (failed) throw new Error("channel closed");
			channel.send(join([Uint8Array.of(3), ephB, key.pub, ct, sig, taggedName]));
			return frames;
		} catch (error) {
			channel.close();
			throw error;
		} finally {
			channel.removeEventListener("message", incoming);
			channel.removeEventListener("close", fail);
			channel.removeEventListener("error", fail);
		}
	}

	return {parseCode, derive, makeKey, prove, hex};
})();
