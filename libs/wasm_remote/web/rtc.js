"use strict";
// Opens the peer-to-peer data channels to the host. The page tells the host its public address
// in a sealed note (a knock) left in the site's mailbox, and finds the host's there; the notes
// open both networks' firewalls, and everything after goes from peer to peer.

const RemoteRtc = (() => {
	const subtle = crypto.subtle, STUN = "stun:stun.cloudflare.com:3478";
	const fail = reason => Object.assign(Error(reason), {reason});
	const ADDRESS = /^(\d{1,3}(?:\.\d{1,3}){3}):(\d{1,5})$/;
	const params = (iv, slot, direction) => ({name: "AES-GCM", iv, additionalData: Uint8Array.of(...slot, direction)});
	const ascii = c => c.charCodeAt(0);

	async function knock(key, slot, addresses) {
		const plain = new Uint8Array(72), view = new DataView(plain.buffer), iv = crypto.getRandomValues(new Uint8Array(12));
		plain.set([2, addresses.length]);
		addresses.forEach((address, i) => {
			const [, ip, port] = ADDRESS.exec(address);
			plain.set(ip.split(".").map(Number), 2 + i * 6);
			view.setUint16(6 + i * 6, +port);
		});
		view.setBigUint64(20, BigInt(Math.floor(Date.now() / 1000)));
		const sealed = new Uint8Array(await subtle.encrypt(params(iv, slot, ascii("k")), key, plain));
		return Uint8Array.of(ascii("K"), ...slot, ...iv, ...sealed);
	}

	// The host's addresses, out of its sealed note.
	async function here(key, slot, note) {
		const plain = new Uint8Array(await subtle.decrypt(params(note.slice(0, 12), slot, ascii("h")), key, note.slice(12)));
		const view = new DataView(plain.buffer), at = i => plain.slice(i, i + 4).join(".") + ":" + view.getUint16(i + 4);
		if (plain[0] !== 1) return [];
		return plain[1] & 1 ? [at(2), at(16)] : [at(2)];
	}

	// Leaves the note until the host answers it. `false` when there is no way to the mailbox.
	async function rendezvous(keys, addresses, signal, found) {
		const key = await subtle.importKey("raw", keys.knockKey, "AES-GCM", false, ["encrypt", "decrypt"]);
		while (!signal.aborted) {
			const reply = await fetch("./knock", {method: "POST", body: await knock(key, keys.knockSlot, addresses), signal,
				mode: "same-origin", credentials: "omit", referrerPolicy: "no-referrer", redirect: "error"});
			if (reply.status !== 200) throw fail("no-mailbox");
			const body = new Uint8Array(await reply.arrayBuffer());
			// "D" and the host's note, or "N": nobody waits there yet.
			if (body.length === 101 && body[0] === ascii("D")) return found(await here(key, keys.knockSlot, body.slice(1)));
			await new Promise(done => setTimeout(done, 700));
		}
	}

	const reflexive = sdp => [...new Set(Array.from(sdp.matchAll(/^a=candidate:\S+ 1 udp \d+ (\d+(?:\.\d+){3}) (\d+) typ srflx\b/gim), m => m[1] + ":" + m[2]))].slice(0, 3);

	// Resolves to {pc, lines, live}: the ordered channel and the one for live messages.
	async function connect(hint, keys, timeoutMs = 25000) {
		const pc = new RTCPeerConnection({iceServers: [{urls: STUN}]}), stop = new AbortController();
		const lines = pc.createDataChannel("remote", {negotiated: true, id: 0, ordered: true});
		const live = pc.createDataChannel("remote-live", {negotiated: true, id: 1, ordered: false, maxRetransmits: 0});
		lines.binaryType = live.binaryType = "arraybuffer";
		let timer, mailbox = null;
		try {
			await new Promise(async (yes, no) => {
				timer = setTimeout(() => no(mailbox || fail("no-answer")), timeoutMs);
				lines.onopen = yes;
				try {
					const offer = await pc.createOffer();
					const mid = /^a=mid:(\S+)/m.exec(offer.sdp)[1], known = new Set();
					const line = address => {
						const [, ip, port] = ADDRESS.exec(address);
						known.add(address);
						return `candidate:${known.size} 1 udp ${2130706431 - 256 * known.size} ${ip} ${+port} typ host`;
					};
					// Gathering is over, or has what the knock needs.
					const gathered = new Promise(done => {
						setTimeout(done, 4000);
						pc.onicecandidate = ({candidate}) => { if (!candidate || reflexive(pc.localDescription.sdp).length) done(); };
					});
					await pc.setLocalDescription(offer);
					const pin = RemoteLink.hex(hint.fingerprint).toUpperCase().match(/../g).join(":");
					await pc.setRemoteDescription({type: "answer", sdp: [
						"v=0", "o=- 1 2 IN IP4 127.0.0.1", "s=-", "t=0 0", "a=group:BUNDLE " + mid, "a=ice-lite",
						"m=application 9 UDP/DTLS/SCTP webrtc-datachannel", "c=IN IP4 0.0.0.0", "a=mid:" + mid,
						"a=ice-ufrag:" + keys.ufrag, "a=ice-pwd:" + keys.pwd, "a=fingerprint:sha-256 " + pin, "a=setup:passive",
						"a=sctp-port:5000", "a=max-message-size:65536",
						...[hint.public, hint.lan].filter(Boolean).map(a => "a=" + line(a)), "",
					].join("\r\n")});
					if (!hint.knock) return;
					await gathered;
					const own = reflexive(pc.localDescription.sdp);
					// Without a public address the two may still share a network.
					if (!own.length) { mailbox = fail("no-address"); return; }
					await rendezvous(keys, own, stop.signal, async addresses => {
						for (const address of addresses) if (!known.has(address)) await pc.addIceCandidate({candidate: line(address), sdpMid: mid});
						mailbox = fail("blocked");
					});
				} catch (error) { mailbox = error.reason ? error : fail("no-mailbox"); }
			});
			return {pc, lines, live};
		} catch (error) {
			pc.close();
			throw error;
		} finally {
			clearTimeout(timer);
			stop.abort();
			lines.onopen = pc.onicecandidate = null;
		}
	}
	return {connect};
})();
