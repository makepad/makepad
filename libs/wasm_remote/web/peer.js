"use strict";
// The public page of a single-use link. Nothing happens until the person taps Connect, so a
// program that only looks at the link (a chat's preview) never uses it up. Then: the link to
// the host, its web app over it, and the app's messages. The app itself runs in a frame without
// an origin: it is the host's code, and must not reach what this site keeps for other pages.

(() => {
	const V = RemoteView, $ = id => document.getElementById(id);
	const STATUS = 1, GET = 2, CHUNK = 3, READY = 4, APP = 5;
	const LINK = 0, AHEAD = 4;
	const WHY = {
		"no-answer": ["The device did not answer.", "It may be off or offline, or the link was replaced or has run out. Make a new one on it."],
		"no-mailbox": ["The meeting point can't be reached.", "Check this device's internet connection."],
		"no-address": ["This network hides its public address.", "Try the same Wi-Fi as the device, or mobile data."],
		blocked: ["The two networks don't let each other in.", "Try the same Wi-Fi as the device, or mobile data."],
		refused: ["This link has been used.", "It opens in one browser only. Make a new one on the device."],
	};
	const code = location.hash.slice(1), hint = RemoteLink.parseCode(code);
	let keys, device, frame, port, build, current;

	const saved = () => { try { return JSON.parse(sessionStorage.getItem("remote " + code)); } catch { return null; } };
	const browser = () => {
		const agent = navigator.userAgent, pick = list => list.find(([mark]) => agent.includes(mark))?.[1];
		return [pick([["Edg/", "Edge"], ["Firefox/", "Firefox"], ["Chrome/", "Chrome"], ["Safari/", "Safari"]]) || "Browser",
			pick([["iPhone", "iPhone"], ["iPad", "iPad"], ["Android", "Android"], ["Mac", "Mac"], ["Windows", "Windows"], ["Linux", "Linux"]])].filter(Boolean).join(", ");
	};

	async function unpack(wire, name, bundle) {
		const stream = new Blob([wire]).stream().pipeThrough(new DecompressionStream(name));
		const archive = new Uint8Array(await new Response(stream).arrayBuffer());
		if (archive.length !== bundle.raw_bytes) throw Error("The web app arrived damaged.");
		return archive;
	}

	// The bundle, a few chunks asked ahead of the ones that arrive.
	async function download(link, bundle) {
		let brotli = !!bundle.br;
		if (brotli) try { new DecompressionStream("brotli"); } catch { brotli = false; }
		const wire = brotli ? bundle.br : bundle.gz, bytes = new Uint8Array(wire.bytes), start = performance.now();
		const wanted = Uint8Array.of(brotli ? 0 : 1, ...wire.sha256.match(/../g).map(b => parseInt(b, 16)));
		let at = 0, next = 0;
		V.restart();
		const ask = () => link.send(GET, next++, wanted);
		return new Promise((done, no) => {
			link.lost.then(() => no(Error("The connection was lost.")));
			link.chunk = (index, chunk) => {
				if (!chunk.length) return no(Error("The device replaced its web app."));
				bytes.set(chunk, index * bundle.chunk_bytes);
				at += chunk.length;
				if (next < wire.chunks) ask();
				if (at === bytes.length) done(unpack(bytes, brotli ? "brotli" : "gzip", bundle));
			};
			link.part = (index, size) => {
				const got = at + size, end = brotli ? "br_end" : "gz_end";
				const part = bundle.parts.find(part => got < part[end]);
				const speed = got / Math.max(1, performance.now() - start) * 1000;
				V.show(part ? "Loading " + part.label.toLowerCase() + "…" : "Opening…",
					V.size(got) + " of " + V.size(bytes.length) + " · " + V.size(speed) + "/s", got / bytes.length);
			};
			while (next < Math.min(AHEAD, wire.chunks)) ask();
		});
	}

	function openFrame(archive) {
		return new Promise((done, no) => {
			const channel = new MessageChannel(), old = frame;
			frame = document.createElement("iframe");
			frame.setAttribute("sandbox", "allow-scripts allow-pointer-lock");
			frame.setAttribute("allow", "clipboard-write; fullscreen; autoplay");
			frame.src = "sandbox.html";
			frame.onload = () => { frame.contentWindow.postMessage({archive, webgl2: !!old}, "*", [channel.port2]); };
			port = channel.port1;
			port.onmessage = ({data}) => {
				if (data.first) { V.hide(); frame.focus(); done(); }
				else if (data.failed) no(Error(data.failed));
				else if (data.webgl2) openFrame(archive).then(done, no);
				else current?.send(APP, data.channel, new Uint8Array(data.bytes));
			};
			old?.remove();
			document.body.prepend(frame);
		});
	}
	const up = on => port?.postMessage({channel: LINK, bytes: Uint8Array.of(on ? 1 : 0)});

	// One connection, from the first packet to its end. Resolves to how it ended.
	async function session() {
		const {pc, lines, live} = await RemoteRtc.connect(hint, keys);
		const link = {status: () => {}, chunk: () => {}, part: () => {}};
		try {
			const over = new Promise(done => {
				lines.onclose = lines.onerror = done;
				pc.onconnectionstatechange = () => { if (pc.connectionState === "failed" || pc.connectionState === "closed") done(); };
			});
			link.lost = over;
			const frames = await RemoteLink.prove(lines, {gate: keys.gate, fingerprint: hint.fingerprint, key: device, label: browser()});
			link.send = async (type, rid, payload) => {
				try { for (const message of await frames.seal(type, 0, rid, payload)) lines.send(message); } catch { pc.close(); }
			};
			let told, proved = false;
			const first = new Promise(done => { told = done; });
			lines.onmessage = async ({data}) => {
				let message;
				try { message = await frames.open(data, (type, rid, size) => { if (type === CHUNK) link.part(rid, size); }); } catch { return; }
				if (!message) return;
				const {type, rid, payload} = message;
				if (type === STATUS) {
					proved = true;
					const status = JSON.parse(new TextDecoder().decode(payload));
					link.status(status);
					told(status);
				}
				else if (type === CHUNK) link.chunk(rid, payload);
				else if (type === APP) { const bytes = payload.slice().buffer; port?.postMessage({channel: rid, bytes}, [bytes]); }
			};
			live.onmessage = async ({data}) => {
				let message;
				try { message = await frames.openLive(data); } catch { return; }
				if (message) port?.postMessage({channel: message.channel, bytes: message.bytes.buffer}, [message.bytes.buffer]);
			};
			let status = await Promise.race([first, over]);
			// The host answers a wrong proof with silence and an end.
			if (!proved) throw Object.assign(Error("refused"), {reason: "refused"});
			sessionStorage.setItem("remote " + code, JSON.stringify(device.saved));
			V.title(status.app);
			if (status.threaded) throw Error("This app's web client needs its local page.");
			while (!status.ready) {
				if (status.progress) V.building(status.progress);
				else V.show("The web app is not available.", status.message || "", 0);
				status = await Promise.race([new Promise(done => { link.status = done; }), over]);
				if (!status?.app) throw Error("The connection was lost.");
			}
			// A newer client than the one that runs here.
			if (build && build !== status.build_id) return location.reload();
			if (!build) {
				const archive = await download(link, status.bundle);
				V.show("Opening…", "", 1);
				await openFrame(archive);
				build = status.build_id;
			}
			link.status = s => { if (s.ready && !s.stale && s.build_id !== build) location.reload(); else V.note(s.updating ? "Updating the web app…" : ""); };
			current = link;
			await link.send(READY, 0, new Uint8Array(0));
			up(true);
			V.note("");
			await over;
		} finally {
			if (current === link) { current = null; up(false); }
			pc.close();
		}
	}

	async function run() {
		$("go").hidden = true;
		V.show("Connecting…");
		keys ||= await RemoteLink.derive(hint.secret);
		device ||= await RemoteLink.makeKey(saved());
		let wait = 1000, since = Date.now();
		for (;;) {
			try { await session(); since = Date.now(); wait = 1000; }
			catch (error) {
				const [line, detail] = WHY[error.reason] || ["The web app could not be opened.", error.message];
				// A client that runs waits for its host; one that never came up says why.
				if (!build || error.reason === "refused" || Date.now() - since > 600000) {
					V.note("");
					V.failed(line, detail);
					$("go").textContent = "Try again";
					$("go").hidden = error.reason === "refused";
					return;
				}
			}
			V.note("Reconnecting…");
			await new Promise(done => setTimeout(done, wait));
			wait = Math.min(wait * 2, 15000);
		}
	}

	$("go").onclick = () => { $("bar").hidden = false; V.restart(); run(); };
	addEventListener("hashchange", () => location.reload());
	if (!hint) { V.failed("Open the whole link.", "Scan the code the app shows, or paste its complete address."); $("go").hidden = true; }
	else if (saved()) run();
	else { V.show("Open the app on this device?", "The link works once, in this browser.", 0); $("bar").hidden = true; }
})();
