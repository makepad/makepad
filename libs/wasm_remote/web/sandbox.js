"use strict";
// The host's client, alone in its frame: no origin, no storage, no network. All it has is the
// port to the page.

addEventListener("message", async ({data: {archive, webgl2}, ports: [port], source}) => {
	if (source !== parent || !port) return;
	const canvas = document.getElementById("app");
	if (webgl2) canvas.setAttribute("webgl2", "");
	try {
		await WasmRemote.open(archive, canvas, port, {
			onFirstFrame: () => port.postMessage({first: true}),
			onWebGpuFallback: () => port.postMessage({webgl2: true}),
		});
	} catch (error) { port.postMessage({failed: String(error?.message || error)}); }
}, {once: true});
parent.postMessage({threads: WasmRemote.threads()}, "*");
