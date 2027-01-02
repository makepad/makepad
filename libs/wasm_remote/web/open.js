"use strict";
// Opens a packed app: the bundle's archive read, its runtime imported, the client started.
// Both pages use it: the one a machine serves on its own network, and the frame of the peer page.

const WasmRemote = (() => {
	const KINDS = {runtime: 1, wasm: 2, manifest: 5}, LIVE = 1;

	// The archive's table: {kind, path, bytes} of each file.
	function parse(archive) {
		const view = new DataView(archive.buffer, archive.byteOffset, archive.byteLength);
		const word = at => view.getUint32(at, true);
		if (archive.length < 20 || word(0) !== 0x4257544d || word(4) !== 1 || word(8)) throw Error("This is not a web app bundle.");
		const files = [], end = 20 + word(16);
		let at = 20;
		for (let n = word(12); n > 0; n--) {
			if (at + 12 > end) throw Error("The bundle's table is damaged.");
			const kind = archive[at], len = view.getUint16(at + 2, true), offset = word(at + 4), size = word(at + 8);
			const path = new TextDecoder().decode(archive.subarray(at + 12, at + 12 + len));
			if (offset + size > archive.length) throw Error("The bundle is cut short.");
			files.push({kind, path, bytes: archive.subarray(offset, offset + size)});
			at += 12 + len;
		}
		return files;
	}

	// The client's end of `bridge`. After a stall it gets the newest live message of those that
	// wait, not every one it missed: a turn through the page's queue comes behind them all.
	function newest(bridge) {
		const turn = new MessageChannel();
		let receive, live;
		turn.port1.onmessage = () => { const data = live; live = null; receive({data}); };
		return {
			postMessage: (message, transfer) => bridge.postMessage(message, transfer),
			addEventListener: (_, listener) => { receive = listener; },
			start: () => {
				bridge.onmessage = ({data}) => {
					if (data.channel !== LIVE) return receive({data});
					if (!live) turn.port2.postMessage(0);
					live = data;
				};
			},
		};
	}

	// Starts the client on `canvas`. `bridge` carries {channel, bytes} messages both ways.
	async function open(archive, canvas, bridge, opts) {
		const files = parse(archive), one = kind => files.find(file => file.kind === kind)?.bytes;
		const url = URL.createObjectURL(new Blob([one(KINDS.runtime)], {type: "text/javascript"}));
		let host;
		try { host = await import(url); } finally { URL.revokeObjectURL(url); }
		const resources = new Map(files.filter(file => file.kind > KINDS.wasm && file.kind < KINDS.manifest).map(file => [file.path, file.bytes]));
		return host.start_peer_app(one(KINDS.wasm), canvas, newest(bridge), {resources, offlineResourcesOnly: true, ...opts});
	}

	// The step of an unpacked byte count: the part it falls in, and how far along the whole is.
	function step(bundle, unpacked) {
		let end = 0;
		for (const part of bundle.parts) {
			end += part.raw_bytes;
			if (unpacked < end) return {label: part.label, done: unpacked / bundle.raw_bytes};
		}
		return {label: "", done: 1};
	}

	// Whether this page may run worker threads. A browser says no on plain HTTP, except to the
	// computer it runs on.
	const threads = () => !!self.crossOriginIsolated && typeof SharedArrayBuffer === "function";

	return {parse, newest, open, step, threads};
})();
