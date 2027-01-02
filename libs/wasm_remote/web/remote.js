"use strict";
// The page a machine serves on its own network: waits for the bundle, opens the client, and
// carries its messages over one WebSocket that comes back by itself.

(() => {
	const V = RemoteView, LINK = 0, LINES = 2;
	const sleep = ms => new Promise(done => setTimeout(done, ms));
	const socket = document.documentElement.dataset.socket;
	const threads = WasmRemote.threads();
	let build, threaded;

	async function status() {
		const reply = await fetch("wasm/status" + (threads ? "?threads=1" : ""), {cache: "no-store"});
		if (!reply.ok) throw Error("status " + reply.status);
		return reply.json();
	}

	// Waits for a bundle, showing the build that makes it.
	async function ready() {
		for (;;) {
			let s;
			try { s = await status(); } catch { V.show("Waiting for the device…"); await sleep(1500); continue; }
			V.title(s.app);
			if (s.ready) return s;
			if (s.progress) V.building(s.progress);
			else V.failed("The web app is not available.", s.message || "");
			await sleep(s.progress ? 400 : Math.max(2, s.retry_after_secs) * 1000);
			document.getElementById("bar").hidden = false;
		}
	}

	async function download(bundle) {
		const reply = await fetch(threaded ? "wasm/threaded.mtwb" : "wasm/bundle.mtwb");
		if (!reply.ok) throw Error("bundle " + reply.status);
		const archive = new Uint8Array(bundle.raw_bytes), body = reply.body.getReader();
		let at = 0;
		V.restart();
		for (;;) {
			const {done, value} = await body.read();
			if (done) break;
			// The device replaced the bundle between the two requests.
			if (at + value.length > archive.length) throw Error("another bundle");
			archive.set(value, at);
			at += value.length;
			const {label, done: part} = WasmRemote.step(bundle, at);
			V.show(label ? "Loading " + label.toLowerCase() + "…" : "Opening…", V.size(at) + " of " + V.size(bundle.raw_bytes), part);
		}
		if (at !== archive.length) throw Error("cut short");
		return archive;
	}

	// The client's bridge. What it sends while the link is down is dropped: a control that
	// arrives late would act on a state the person no longer sees. The caller connects it once
	// the client's first picture is up: live messages would only wait behind its start, and
	// make its first frames late.
	function bridge() {
		const {port1, port2} = new MessageChannel(), text = new TextDecoder();
		let ws, wait = 500;
		const up = on => { port1.postMessage({channel: LINK, bytes: Uint8Array.of(on ? 1 : 0)}); V.note(on ? "" : "Reconnecting…"); };
		port1.onmessage = ({data: {channel, bytes}}) => {
			if (ws?.readyState !== WebSocket.OPEN) return;
			if (channel === LINES) return ws.send(text.decode(bytes));
			const message = new Uint8Array(bytes.byteLength + 1);
			message[0] = channel;
			message.set(new Uint8Array(bytes), 1);
			ws.send(message);
		};
		function connect() {
			ws = new WebSocket(location.origin.replace(/^http/, "ws") + "/ws/" + socket);
			ws.binaryType = "arraybuffer";
			let opened = false;
			ws.onopen = () => { opened = true; wait = 500; up(true); };
			ws.onmessage = ({data}) => {
				if (typeof data === "string") return;
				const bytes = data.slice(1);
				port1.postMessage({channel: new Uint8Array(data)[0], bytes}, [bytes]);
			};
			ws.onclose = () => {
				if (opened) up(false);
				setTimeout(connect, wait);
				wait = Math.min(wait * 2, 8000);
				if (opened) updated();
			};
		}
		return {port: port2, connect};
	}

	// A newer build: this page's client may not speak with the device any more.
	async function updated() {
		try {
			const s = await status();
			const now = threaded ? s.threaded : s.bundle;
			if (now && !s.stale && now.build_id !== build) location.reload();
			else if (s.updating) V.note("Updating the web app…");
		} catch {}
	}

	// What this tab learned of a client is no word about the next build: that a threaded one did
	// not start ("single"), or that the browser refused its WebGPU shaders (the client's own record).
	function forget(s) {
		const builds = [s.bundle, s.threaded].map(bundle => bundle?.build_id).join();
		if (sessionStorage.getItem("builds") === builds) return;
		for (const key of ["single", "makepad_webgpu_fallback"]) sessionStorage.removeItem(key);
		sessionStorage.setItem("builds", builds);
	}

	async function start() {
		for (let tries = 1; ; tries++) {
			const s = await ready();
			forget(s);
			threaded = !!s.threaded && !sessionStorage.getItem("single");
			const bundle = threaded ? s.threaded : s.bundle;
			try {
				const archive = await download(bundle);
				build = bundle.build_id;
				V.show("Opening…", "", 1);
				const canvas = document.createElement("canvas");
				document.body.prepend(canvas);
				const link = bridge();
				await WasmRemote.open(archive, canvas, link.port, {
					onFirstFrame: () => { V.hide(); link.connect(); },
					// The reload finds the record of it, and draws with WebGL2.
					onWebGpuFallback: () => location.reload(),
				});
				setInterval(updated, 5000);
				return;
			} catch (error) {
				if (tries < 3 && !document.querySelector("canvas")) { await sleep(1000); continue; }
				if (threaded) { sessionStorage.setItem("single", "1"); return location.reload(); }
				V.failed("The web app could not start.", String(error?.message || error));
				return;
			}
		}
	}
	start();
})();
