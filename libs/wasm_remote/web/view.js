"use strict";
// The loading view both pages show: a title, one line of what happens, a bar, and a detail line.

const RemoteView = (() => {
	const $ = id => document.getElementById(id);
	const size = n => n >= 1048576 ? (n / 1048576).toFixed(1) + " MB" : Math.ceil(n / 1024) + " KB";
	const time = ms => { const s = Math.floor(ms / 1000); return s < 60 ? s + " s" : Math.floor(s / 60) + " min " + (s % 60) + " s"; };
	let shown = 0;

	// `done` from 0 to 1, or null where there is nothing to measure.
	function show(line, detail = "", done = null) {
		$("load").hidden = false;
		$("line").textContent = line;
		$("detail").textContent = detail;
		$("bar").classList.toggle("wait", done === null);
		// A bar that goes back reads as a fault.
		if (done !== null) shown = Math.max(shown, done);
		$("fill").style.width = (done === null ? 100 : shown * 100) + "%";
	}
	const restart = () => { shown = 0; };

	function title(name) {
		if (!name) return;
		$("name").textContent = document.title = name;
	}

	function building(p) {
		const steps = p.total > 0 ? Math.min(p.compiled, p.total) + " of " + p.total : "";
		show(p.detail || "Building the web app…", [p.phase === "compiling" ? p.current : "", steps, time(p.elapsed_ms)].filter(Boolean).join(" · "), p.percent / 100);
	}

	const failed = (line, detail) => { show(line, detail, 0); $("bar").hidden = true; };
	const hide = () => { $("load").hidden = true; };
	// The strip over a running client: the link is lost, or a newer build is ready.
	function note(text, action) {
		$("note").hidden = !text;
		$("note").textContent = text || "";
		$("note").onclick = action || null;
	}
	return {show, restart, title, building, failed, hide, note, size};
})();
