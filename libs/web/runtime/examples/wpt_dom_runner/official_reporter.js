
;(function () {
    const seen = new Set();
    const log = (...fields) => console.log("WPT\t" + fields.map(s => String(s).replace(/[\r\n\t]/g, " ")).join("\t"));
    function register(t) {
        if (!seen.has(t.index)) { seen.add(t.index); log("BEGIN", t.index, t.name, "async"); }
    }
    add_test_state_callback(register);
    add_result_callback(t => {
        register(t);
        log("RESULT", t.index, ["PASS", "FAIL", "TIMEOUT", "ERROR", "ERROR"][t.status] || "ERROR", t.message || "");
    });
    add_completion_callback((tests, status) => {
        if (status.status !== 0) log("HARNESS_ERROR", status.message || "harness status " + status.status);
        log("DONE");
    });
    log("READY");
    log("WAIT");
})();
