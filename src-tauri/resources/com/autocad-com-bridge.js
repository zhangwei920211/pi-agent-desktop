// Honey Tier-2 EcosystemBridge: AutoCAD COM Bridge (WSH JScript ES3)
// Constraints:
// - Pure ES3 only (cscript.exe lacks global JSON).
// - Zero eval, zero Function constructor, zero WScript.Shell.
// - Attaches only to an already-running AutoCAD COM instance via GetObject("", "AutoCAD.Application").

(function () {
    var SCRIPT_NAME = "autocad-com-bridge";
    var MAX_JSON_DEPTH = 64;

    function trimStr(s) {
        return String(s).replace(/^\s+|\s+$/g, "");
    }

    function isArray(v) {
        return Object.prototype.toString.call(v) === "[object Array]";
    }

    function hasOwn(obj, key) {
        return Object.prototype.hasOwnProperty.call(obj, key);
    }

    function hex2(n) {
        var digits = "0123456789abcdef";
        return digits.charAt((n >> 4) & 15) + digits.charAt(n & 15);
    }

    function jsonQuoteString(str) {
        var out = "\"";
        var i;
        var ch;
        var code;
        for (i = 0; i < str.length; i++) {
            ch = str.charAt(i);
            code = str.charCodeAt(i);
            if (ch === "\"") {
                out += "\\\"";
            } else if (ch === "\\") {
                out += "\\\\";
            } else if (ch === "\b") {
                out += "\\b";
            } else if (ch === "\f") {
                out += "\\f";
            } else if (ch === "\n") {
                out += "\\n";
            } else if (ch === "\r") {
                out += "\\r";
            } else if (ch === "\t") {
                out += "\\t";
            } else if (code < 0x20 || code > 0x7e) {
                out += "\\u" + hex2(code >>> 8) + hex2(code & 255);
            } else {
                out += ch;
            }
        }
        return out + "\"";
    }

    function jsonStringify(val, depth) {
        var d = depth ? depth : 0;
        var t;
        var parts;
        var i;
        var k;
        var v;
        if (d > MAX_JSON_DEPTH) {
            throw new Error("JSON stringify max depth exceeded");
        }
        if (val === null || val === undefined) {
            return "null";
        }
        t = typeof val;
        if (t === "boolean") {
            return val ? "true" : "false";
        }
        if (t === "number") {
            return isFinite(val) ? String(val) : "null";
        }
        if (t === "string") {
            return jsonQuoteString(val);
        }
        if (isArray(val)) {
            parts = [];
            for (i = 0; i < val.length; i++) {
                v = val[i];
                if (typeof v === "undefined" || typeof v === "function" || typeof v === "unknown") {
                    parts.push("null");
                } else {
                    parts.push(jsonStringify(v, d + 1));
                }
            }
            return "[" + parts.join(",") + "]";
        }
        if (t === "object") {
            parts = [];
            for (k in val) {
                if (hasOwn(val, k)) {
                    v = val[k];
                    if (typeof v !== "undefined" && typeof v !== "function" && typeof v !== "unknown") {
                        parts.push(jsonQuoteString(k) + ":" + jsonStringify(v, d + 1));
                    }
                }
            }
            return "{" + parts.join(",") + "}";
        }
        return "null";
    }

    // Pure ES3 recursive-descent JSON parser.
    function jsonParse(text) {
        if (typeof text !== "string") {
            throw new Error("JSON input must be a string");
        }
        var src = text;
        var len = src.length;
        var pos = 0;
        var depth = 0;

        function fail(msg) {
            throw new Error("JSON parse error at position " + pos + ": " + msg);
        }

        function skipWs() {
            var ch;
            while (pos < len) {
                ch = src.charAt(pos);
                if (ch === " " || ch === "\t" || ch === "\r" || ch === "\n") {
                    pos++;
                } else {
                    break;
                }
            }
        }

        function isHexDigit(ch) {
            return (ch >= "0" && ch <= "9") ||
                (ch >= "a" && ch <= "f") ||
                (ch >= "A" && ch <= "F");
        }

        function isDigit(ch) {
            return ch >= "0" && ch <= "9";
        }

        function parseString() {
            var out = "";
            var ch;
            var esc;
            var hex;
            var i;
            if (src.charAt(pos) !== "\"") {
                fail("expected opening quote");
            }
            pos++;
            while (pos < len) {
                ch = src.charAt(pos++);
                if (ch === "\"") {
                    return out;
                }
                if (ch === "\\") {
                    if (pos >= len) {
                        fail("unterminated escape sequence");
                    }
                    esc = src.charAt(pos++);
                    if (esc === "\"" || esc === "\\" || esc === "/") {
                        out += esc;
                    } else if (esc === "b") {
                        out += "\b";
                    } else if (esc === "f") {
                        out += "\f";
                    } else if (esc === "n") {
                        out += "\n";
                    } else if (esc === "r") {
                        out += "\r";
                    } else if (esc === "t") {
                        out += "\t";
                    } else if (esc === "u") {
                        if (pos + 4 > len) {
                            fail("incomplete unicode escape");
                        }
                        hex = src.slice(pos, pos + 4);
                        for (i = 0; i < 4; i++) {
                            if (!isHexDigit(hex.charAt(i))) {
                                fail("invalid unicode escape");
                            }
                        }
                        out += String.fromCharCode(parseInt(hex, 16));
                        pos += 4;
                    } else {
                        fail("invalid escape character");
                    }
                } else {
                    if (ch.charCodeAt(0) < 0x20) {
                        fail("unescaped control character in string");
                    }
                    out += ch;
                }
            }
            fail("unterminated string");
        }

        function parseNumber() {
            var start = pos;
            var num;
            if (src.charAt(pos) === "-") {
                pos++;
            }
            if (pos >= len) {
                fail("unexpected end in number");
            }
            if (src.charAt(pos) === "0") {
                pos++;
                if (pos < len && isDigit(src.charAt(pos))) {
                    fail("leading zero in number");
                }
            } else if (src.charAt(pos) >= "1" && src.charAt(pos) <= "9") {
                pos++;
                while (pos < len && isDigit(src.charAt(pos))) {
                    pos++;
                }
            } else {
                fail("invalid number");
            }
            if (pos < len && src.charAt(pos) === ".") {
                pos++;
                if (pos >= len || !isDigit(src.charAt(pos))) {
                    fail("expected digit after decimal point");
                }
                while (pos < len && isDigit(src.charAt(pos))) {
                    pos++;
                }
            }
            if (pos < len && (src.charAt(pos) === "e" || src.charAt(pos) === "E")) {
                pos++;
                if (pos < len && (src.charAt(pos) === "+" || src.charAt(pos) === "-")) {
                    pos++;
                }
                if (pos >= len || !isDigit(src.charAt(pos))) {
                    fail("expected exponent digit");
                }
                while (pos < len && isDigit(src.charAt(pos))) {
                    pos++;
                }
            }
            num = Number(src.slice(start, pos));
            if (!isFinite(num)) {
                fail("non-finite number");
            }
            return num;
        }

        function parseArray() {
            var arr = [];
            if (++depth > MAX_JSON_DEPTH) {
                fail("maximum JSON nesting depth exceeded");
            }
            pos++; // '['
            skipWs();
            if (pos < len && src.charAt(pos) === "]") {
                pos++;
                depth--;
                return arr;
            }
            while (true) {
                arr.push(parseValue());
                skipWs();
                if (pos < len && src.charAt(pos) === ",") {
                    pos++;
                } else if (pos < len && src.charAt(pos) === "]") {
                    pos++;
                    depth--;
                    return arr;
                } else {
                    fail("expected ',' or ']' in array");
                }
            }
        }

        function parseObject() {
            var obj = {};
            var key;
            var val;
            if (++depth > MAX_JSON_DEPTH) {
                fail("maximum JSON nesting depth exceeded");
            }
            pos++; // '{'
            skipWs();
            if (pos < len && src.charAt(pos) === "}") {
                pos++;
                depth--;
                return obj;
            }
            while (true) {
                skipWs();
                if (pos >= len || src.charAt(pos) !== "\"") {
                    fail("expected string key in object");
                }
                key = parseString();
                skipWs();
                if (pos >= len || src.charAt(pos) !== ":") {
                    fail("expected ':' after object key");
                }
                pos++;
                val = parseValue();
                if (key !== "__proto__") {
                    obj[key] = val;
                }
                skipWs();
                if (pos < len && src.charAt(pos) === ",") {
                    pos++;
                } else if (pos < len && src.charAt(pos) === "}") {
                    pos++;
                    depth--;
                    return obj;
                } else {
                    fail("expected ',' or '}' in object");
                }
            }
        }

        function parseValue() {
            var ch;
            skipWs();
            if (pos >= len) {
                fail("unexpected end of JSON input");
            }
            ch = src.charAt(pos);
            if (ch === "{") {
                return parseObject();
            }
            if (ch === "[") {
                return parseArray();
            }
            if (ch === "\"") {
                return parseString();
            }
            if (ch === "t") {
                if (src.slice(pos, pos + 4) === "true") {
                    pos += 4;
                    return true;
                }
                fail("invalid literal");
            }
            if (ch === "f") {
                if (src.slice(pos, pos + 5) === "false") {
                    pos += 5;
                    return false;
                }
                fail("invalid literal");
            }
            if (ch === "n") {
                if (src.slice(pos, pos + 4) === "null") {
                    pos += 4;
                    return null;
                }
                fail("invalid literal");
            }
            if (ch === "-" || isDigit(ch)) {
                return parseNumber();
            }
            fail("unexpected character '" + ch + "'");
        }

        var result = parseValue();
        skipWs();
        if (pos !== len) {
            fail("unexpected trailing characters");
        }
        return result;
    }

    function emitSuccess(obj) {
        WScript.Echo(jsonStringify(obj));
        WScript.Quit(0);
    }

    function emitError(code, message, exitCode, extra) {
        var payload = {
            ok: false,
            script: SCRIPT_NAME,
            code: code,
            error: String(message)
        };
        var k;
        var serialized;
        if (extra && typeof extra === "object") {
            for (k in extra) {
                if (hasOwn(extra, k) && typeof extra[k] !== "undefined") {
                    payload[k] = extra[k];
                }
            }
        }
        serialized = jsonStringify(payload);
        try {
            WScript.StdErr.WriteLine(serialized);
        } catch (ignoreErr) {}
        WScript.Echo(serialized);
        WScript.Quit(exitCode ? exitCode : 1);
    }

    function parseCliArgs() {
        var args = WScript.Arguments;
        var out = {
            selfTest: false,
            operation: "",
            hwndRaw: null,
            payloadRaw: null,
            payloadStdin: false
        };
        var i;
        var a;
        var eqIdx;
        var flag;
        var val;

        for (i = 0; i < args.length; i++) {
            a = String(args.Item(i));
            if (a === "--self-test") {
                out.selfTest = true;
            } else if (a === "--payload-stdin") {
                out.payloadStdin = true;
            } else if (a === "--operation" || a === "--hwnd" || a === "--payload") {
                if (i + 1 >= args.length) {
                    emitError("invalid_args", "missing value for " + a, 2);
                }
                val = String(args.Item(++i));
                if (a === "--operation") {
                    out.operation = trimStr(val);
                } else if (a === "--hwnd") {
                    out.hwndRaw = trimStr(val);
                } else {
                    out.payloadRaw = val;
                }
            } else if (a.indexOf("--") === 0 && a.indexOf("=") > 2) {
                eqIdx = a.indexOf("=");
                flag = a.slice(0, eqIdx);
                val = a.slice(eqIdx + 1);
                if (flag === "--operation") {
                    out.operation = trimStr(val);
                } else if (flag === "--hwnd") {
                    out.hwndRaw = trimStr(val);
                } else if (flag === "--payload") {
                    out.payloadRaw = val;
                } else {
                    emitError("invalid_args", "unknown argument: " + flag, 2);
                }
            } else {
                emitError("invalid_args", "unknown argument: " + a, 2);
            }
        }
        return out;
    }

    function containsForbiddenScriptKey(val, depth) {
        var d = depth ? depth : 0;
        var i;
        var k;
        var lower;
        if (d > MAX_JSON_DEPTH || val === null || typeof val !== "object") {
            return false;
        }
        if (isArray(val)) {
            for (i = 0; i < val.length; i++) {
                if (containsForbiddenScriptKey(val[i], d + 1)) {
                    return true;
                }
            }
            return false;
        }
        for (k in val) {
            if (hasOwn(val, k)) {
                lower = String(k).toLowerCase();
                if (lower === "raw_script" || lower === "eval" || lower === "script_body" || lower === "vbs") {
                    return true;
                }
                if (containsForbiddenScriptKey(val[k], d + 1)) {
                    return true;
                }
            }
        }
        return false;
    }

    function loadPayload(cli) {
        var raw = "";
        var parsed;
        if (cli.payloadRaw !== null) {
            raw = trimStr(cli.payloadRaw);
        } else if (cli.payloadStdin) {
            try {
                raw = trimStr(WScript.StdIn.ReadAll());
            } catch (stdinErr) {
                emitError("invalid_payload", "failed reading stdin payload: " + stdinErr.message, 2);
            }
        }
        if (raw === "") {
            return {};
        }
        try {
            parsed = jsonParse(raw);
        } catch (parseErr) {
            emitError("invalid_payload", parseErr.message, 2);
        }
        if (parsed === null || typeof parsed !== "object" || isArray(parsed)) {
            emitError("invalid_payload", "payload must be a JSON object", 2);
        }
        if (containsForbiddenScriptKey(parsed, 0)) {
            emitError("forbidden_payload", "raw inline script keys are forbidden", 2);
        }
        return parsed;
    }

    function formatErr(err) {
        var msg = "";
        if (!err) {
            return "unknown error";
        }
        if (typeof err === "string") {
            return err;
        }
        if (err.description && trimStr(err.description) !== "") {
            msg = trimStr(err.description);
        } else if (err.message && trimStr(err.message) !== "") {
            msg = trimStr(err.message);
        }
        if (typeof err.number === "number") {
            return msg !== "" ? (msg + " (HRESULT " + err.number + ")") : ("HRESULT " + err.number);
        }
        return msg !== "" ? msg : "COM/WSH error";
    }

    function attachAutoCad(operation, hwnd) {
        var app = null;
        try {
            // In WSH JScript, GetObject("", progId) attaches to an active COM instance in ROT.
            app = GetObject("", "AutoCAD.Application");
            if (!hwnd || (Number(app.HWND) >>> 0) !== hwnd) {
                emitError("com_target_mismatch", "AutoCAD target window mismatch", 1, {
                    operation: operation,
                    hwnd: hwnd
                });
            }
        } catch (err) {
            emitError(
                "com_unavailable",
                "AutoCAD.Application COM instance is unavailable: " + formatErr(err),
                1,
                {
                    progId: "AutoCAD.Application",
                    operation: operation,
                    hwnd: hwnd,
                    hresult: err && typeof err.number === "number" ? err.number : null
                }
            );
        }
        if (!app) {
            emitError("com_unavailable", "AutoCAD.Application returned null", 1, {
                progId: "AutoCAD.Application",
                operation: operation,
                hwnd: hwnd
            });
        }
        return app;
    }

    function runExportLayerTable(acad, hwnd) {
        var doc;
        var layersCol;
        var count;
        var i;
        var layer;
        var layers = [];
        try {
            doc = acad.ActiveDocument;
        } catch (docErr) {
            emitError("com_no_active_document", "AutoCAD has no ActiveDocument: " + docErr.message, 1, {
                operation: "acad_export_layer_table",
                hwnd: hwnd
            });
        }
        if (!doc) {
            emitError("com_no_active_document", "AutoCAD ActiveDocument is null", 1, {
                operation: "acad_export_layer_table",
                hwnd: hwnd
            });
        }
        try {
            layersCol = doc.Layers;
            count = Number(layersCol.Count);
            for (i = 0; i < count; i++) {
                layer = layersCol.Item(i);
                layers.push({
                    name: String(layer.Name),
                    on: Boolean(layer.LayerOn),
                    freeze: Boolean(layer.Freeze),
                    lock: Boolean(layer.Lock),
                    color: Number(layer.Color),
                    linetype: String(layer.Linetype)
                });
            }
        } catch (iterErr) {
            emitError("com_operation_failed", "failed reading AutoCAD layer table: " + iterErr.message, 1, {
                operation: "acad_export_layer_table",
                hwnd: hwnd
            });
        }
        emitSuccess({
            ok: true,
            script: SCRIPT_NAME,
            operation: "acad_export_layer_table",
            hwnd: hwnd,
            document: String(doc.Name),
            layerCount: layers.length,
            layers: layers
        });
    }

    var cli = parseCliArgs();
    if (cli.selfTest) {
        emitSuccess({
            ok: true,
            mode: "self-test",
            script: SCRIPT_NAME,
            engine: "wsh-jscript-es3",
            operations: ["acad_export_layer_table"]
        });
    }

    if (cli.operation === "") {
        emitError("invalid_args", "--operation is required unless --self-test is specified", 2);
    }

    if (cli.operation !== "acad_export_layer_table") {
        emitError("unsupported_operation", "unsupported AutoCAD bridge operation: " + cli.operation, 2, {
            operation: cli.operation
        });
    }

    var hwnd = 0;
    if (cli.hwndRaw !== null) {
        if (!/^\d+$/.test(cli.hwndRaw)) {
            emitError("invalid_args", "--hwnd must be a non-negative integer", 2, {
                hwnd: cli.hwndRaw
            });
        }
        hwnd = parseInt(cli.hwndRaw, 10);
    }

    loadPayload(cli);
    var acad = attachAutoCad(cli.operation, hwnd);

    runExportLayerTable(acad, hwnd);
})();
