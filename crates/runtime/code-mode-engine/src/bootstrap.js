((createCodeTools, valueHelpers, installWebGlobals) => {
  const { stringify, storeSnapshot, normalizeImage, normalizeAudio, generatedImageItems } = valueHelpers;
  const native = (name) => {
    const value = globalThis[name];
    delete globalThis[name];
    return value;
  };
  const nativeTool = native("__nanocodeTool");
  const nativeSyncTool = native("__nanocodeSyncTool");
  const nativeContent = native("__nanocodeContent");
  const nativeText = native("__nanocodeText");
  const nativeLoad = native("__nanocodeLoad");
  const nativeStore = native("__nanocodeStore");
  const nativeNotify = native("__nanocodeNotify");
  const nativeYield = native("__nanocodeYield");
  const nativeSetTimeout = native("__nanocodeSetTimeout");
  const nativeClearTimeout = native("__nanocodeClearTimeout");
  const nativeValue = native("__nanocodeValue");
  const nativeSettled = native("__nanocodeSettled");
  const nativeNext = native("__nanocodeNext");
  const nativeSettle = native("__nanocodeSettle");
  const nativeCatalog = native("__nanocodeCatalog");
  const nativeExit = native("__nanocodeExit");
  const definitionsJson = native("__nanocodeDefinitions");
  const preludeSource = native("__nanocodePrelude");
  const preludeAtSetup = native("__nanocodePreludeAtSetup");
  const nativeQuiet = native("__nanocodeQuiet");
  const nativeBytes = {
    put: native("__nanocodeBytesPut"),
    take: native("__nanocodeBytesTake"),
    text: native("__nanocodeBytesText"),
    discard: native("__nanocodeBytesDiscard"),
    decode: native("__nanocodeBytesDecode"),
    encode: native("__nanocodeBytesEncode"),
    toBase64: native("__nanocodeBytesToBase64"),
    fromBase64: native("__nanocodeBytesFromBase64"),
    digest: native("__nanocodeBytesDigest"),
    random: native("__nanocodeBytesRandom"),
  };
  if (nativeBytes.put) {
    globalThis.__nanocodeBytes = {
      put: nativeBytes.put,
      take: (id) => nativeBytes.take(id).buffer,
      text: nativeBytes.text,
      discard: nativeBytes.discard,
      decode: nativeBytes.decode,
      encode: (value) => nativeBytes.encode(value).buffer,
      toBase64: nativeBytes.toBase64,
      fromBase64: (text) => nativeBytes.fromBase64(text).buffer,
      digest: (algorithm, buffer, offset, length) => nativeBytes.digest(algorithm, buffer, offset, length).buffer,
      random: (length) => nativeBytes.random(length).buffer,
    };
  }
  for (const name of ["console"]) delete globalThis[name];
  const OriginalDate = Date;
  const clockNow = () => nativeValue(0);
  function JournaledDate(...args) {
    if (new.target === undefined) return new OriginalDate(clockNow()).toString();
    if (new.target === JournaledDate) {
      if (args.length === 1) return new OriginalDate(args[0]);
      if (args.length === 0) return new OriginalDate(clockNow());
    }
    return Reflect.construct(OriginalDate, args.length === 0 ? [clockNow()] : args, new.target);
  }
  Object.setPrototypeOf(JournaledDate, OriginalDate);
  JournaledDate.prototype = OriginalDate.prototype;
  Object.defineProperty(JournaledDate, "name", { value: "Date", configurable: true });
  Object.defineProperty(JournaledDate, "length", { value: 7, configurable: true });
  Object.defineProperty(JournaledDate, "now", { value: clockNow, writable: true, configurable: true });
  OriginalDate.prototype.constructor = JournaledDate;
  Object.defineProperty(globalThis, "Date", { value: JournaledDate, writable: true, configurable: true });
  const originalRandom = Math.random;
  Object.defineProperty(Math, "random", { value: () => nativeValue(2, originalRandom()), writable: true, configurable: true });
  const journaledPerformance = Object.create(null, {
    now: { value: () => nativeValue(1), writable: true, configurable: true },
  });
  Object.defineProperty(globalThis, "performance", { value: journaledPerformance, writable: true, configurable: true, enumerable: true });
  const AsyncFunction = Object.getPrototypeOf(async function () {}).constructor;
  const bodyLine = Number(/<input>:(\d+):/.exec(new Function("return new Error().stack")())?.[1] ?? 1);
  const jsonParse = JSON.parse;
  const jsonStringify = JSON.stringify;
  const objectToString = Object.prototype.toString;
  const hasOwn = Object.prototype.hasOwnProperty;
  const cloneValue = typeof globalThis.structuredClone === "function"
    ? globalThis.structuredClone
    : (value) => value === undefined
      ? undefined
      : jsonParse(jsonStringify(value));
  const now = typeof globalThis.performance?.now === "function"
    ? () => globalThis.performance.now()
    : () => Date.now();
  installWebGlobals({
    random: (length) => nativeBytes.random(length).buffer,
    digest: (algorithm, buffer, offset, length) => nativeBytes.digest(algorithm, buffer, offset, length).buffer,
    setTimeout,
    uncaught,
    clockNow,
    monotonicNow: () => nativeValue(1),
  });
  const timers = new Map();
  let stopCell = () => {};
  let settle = () => {};
  let failure;

  function isError(value) {
    return value instanceof Error || objectToString.call(value) === "[object Error]";
  }

  function indent(text, prefix = "  ") {
    return text.replace(/^/gm, prefix);
  }

  function located(stack) {
    return stack.replace(/<input>:(\d+):/g, (match, line) => "<input>:" + (line - bodyLine + 1) + ":");
  }

  function errorText(error, seen = []) {
    const name = error.name === undefined ? "Error" : String(error.name);
    const message = error.message === undefined ? "" : String(error.message);
    const label = message ? name + ": " + message : name;
    const stack = typeof error.stack === "string" ? located(error.stack.replace(/\n+$/, "")) : "";
    let text = !stack ? label : stack.startsWith(label) || /^\S/.test(stack) && !/^\s*at /.test(stack) ? stack : label + "\n" + stack;
    if (seen.length >= 8 || seen.includes(error)) return text;
    const inner = [...seen, error];
    const details = [];
    if (hasOwn.call(error, "cause")) details.push("[cause]: " + describe(error.cause, inner));
    if (typeof AggregateError === "function" && error instanceof AggregateError && Array.isArray(error.errors)) {
      details.push(error.errors.length
        ? "[errors]: [\n" + error.errors.map((item) => indent(describe(item, inner))).join(",\n") + "\n]"
        : "[errors]: []");
    }
    if (details.length) text += " {\n" + details.map((detail) => indent(detail)).join("\n") + "\n}";
    return text;
  }

  function special(value) {
    if (typeof value === "bigint") return value + "n";
    if (typeof value === "symbol") return value.toString();
    if (typeof value === "function") {
      return /^class[\s{]/.test(Function.prototype.toString.call(value))
        ? "[class " + (value.name || "(anonymous)") + "]"
        : "[Function: " + (value.name || "(anonymous)") + "]";
    }
    if (value === null || typeof value !== "object") return value;
    if (isError(value)) return errorText(value);
    if (value instanceof Map) {
      return [...value.keys()].every((key) => typeof key === "string" || typeof key === "number")
        ? Object.fromEntries(value)
        : [...value.entries()];
    }
    if (value instanceof Set) return [...value];
    if (value instanceof RegExp) return String(value);
    if (value instanceof Promise) return "Promise";
    if (value instanceof WeakMap || value instanceof WeakSet) return objectToString.call(value).slice(8, -1);
    if (value instanceof ArrayBuffer) return "ArrayBuffer(" + value.byteLength + ")";
    if (ArrayBuffer.isView(value) && !(value instanceof DataView)) {
      return value.length <= 1000
        ? Array.from(value, (item) => typeof item === "bigint" ? item + "n" : item)
        : value.constructor.name + "(" + value.length + ")";
    }
    return value;
  }

  function encode(value, limit) {
    const depths = new Map();
    const path = [];
    const onPath = new Set();
    return jsonStringify(value, function (key, item) {
      const depth = (depths.get(this) ?? -1) + 1;
      const original = item;
      item = special(item);
      if (item === null || typeof item !== "object") return item;
      while (path.length > depth) onPath.delete(path.pop());
      if (onPath.has(original) || onPath.has(item)) return "[Circular]";
      if (depth > limit) return Array.isArray(item) ? "[Array]" : "[Object]";
      path.push(original);
      onPath.add(original);
      onPath.add(item);
      depths.set(item, depth);
      return item;
    });
  }

  function inspect(value, limit = Infinity) {
    if (typeof value === "string") return jsonStringify(value);
    if (typeof value === "bigint" || typeof value === "symbol" || typeof value === "function") return special(value);
    if (value === null || typeof value !== "object") return String(value);
    if (isError(value)) return errorText(value);
    try {
      return encode(value, limit) ?? String(value);
    } catch (error) {
      if (!(error instanceof RangeError) || limit <= 64) return String(value);
      return inspect(value, 64);
    }
  }

  function describe(value, seen = []) {
    return isError(value) ? errorText(value, seen) : inspect(value);
  }

  function thrownText(value) {
    if (isError(value)) return errorText(value);
    if (typeof value === "string" && value) return value;
    return "Uncaught " + inspect(value);
  }

  function uncaught(reason, rejection) {
    const message = rejection
      ? "Unhandled promise rejection: " + describe(reason)
      : thrownText(reason);
    failure ??= message;
    stopCell();
    return message;
  }

  function failureText(payload) {
    if (typeof payload === "string") return payload;
    if (payload === null || typeof payload !== "object") return payload === undefined ? "" : jsonStringify(payload);
    if (Array.isArray(payload.content)) {
      const texts = payload.content
        .map((item) => typeof item?.text === "string" ? item.text : "")
        .filter(Boolean);
      if (texts.length) return texts.join("\n");
    }
    for (const key of ["message", "error", "detail"]) {
      if (typeof payload[key] === "string" && payload[key]) return payload[key];
    }
    return jsonStringify(payload) ?? "";
  }

  function toolFailure(name, payload) {
    if (payload instanceof Error) return payload;
    const message = failureText(payload) || `tool ${name} failed`;
    const error = new Error(message);
    Object.defineProperty(error, "message", { value: message, enumerable: true, configurable: true, writable: true });
    error.stack = `Error: ${message}`;
    error.tool = name;
    if (payload !== null && typeof payload === "object") {
      for (const key of Object.keys(payload)) {
        if (key !== "message" && key !== "name" && key !== "stack") error[key] = payload[key];
      }
      Object.defineProperty(error, "detail", { value: payload, configurable: true, writable: true });
    }
    return error;
  }

  function storageKey(value, helper) {
    try {
      return `${value}`;
    } catch {
      throw `${helper} key must be a string`;
    }
  }

  function format(values) {
    if (values.length === 1 && typeof values[0] === "string") return values[0];
    const [first, ...rest] = values;
    let head;
    if (typeof first === "string" && rest.length) {
      head = first.replace(/%([sdifjoOc%])/g, (match, kind) => {
        if (kind === "%") return "%";
        if (!rest.length) return match;
        const value = rest.shift();
        if (kind === "s") {
          if (typeof value === "string") return value;
          if (typeof value === "bigint") return value + "n";
          if (typeof value === "symbol") return value.toString();
          return value !== null && typeof value === "object" && !isError(value) ? inspect(value, 1) : describe(value);
        }
        if (kind === "d" || kind === "i") {
          if (typeof value === "bigint") return value + "n";
          if (typeof value === "symbol" || value !== null && typeof value === "object") return "NaN";
          return String(kind === "i" ? parseInt(value) : Number(value));
        }
        if (kind === "f") return typeof value === "symbol" ? "NaN" : String(parseFloat(value));
        if (kind === "j") {
          try {
            return jsonStringify(value) ?? "undefined";
          } catch (error) {
            return error instanceof TypeError && /circular/i.test(error.message) ? "[Circular]" : String(error);
          }
        }
        if (kind === "c") return "";
        return describe(value);
      });
    } else if (first !== undefined || values.length) {
      head = typeof first === "string" ? first : describe(first);
    } else {
      head = "";
    }
    return [head, ...rest.map((value) => typeof value === "string" ? value : describe(value))].join(" ");
  }

  function tableCell(value) {
    if (typeof value === "string") return "'" + value + "'";
    return describe(value);
  }

  function tableText(data, columns) {
    const rows = data instanceof Map
      ? [...data.entries()]
      : data instanceof Set
        ? [...data].map((value, index) => [index, value])
        : Object.entries(data);
    const keys = [];
    let values = false;
    for (const [, row] of rows) {
      if (row !== null && typeof row === "object") {
        for (const key of Object.keys(row)) if (!keys.includes(key)) keys.push(key);
      } else {
        values = true;
      }
    }
    const chosen = Array.isArray(columns) ? columns.map(String) : keys;
    const header = ["(index)", ...chosen, ...(values ? ["Values"] : [])];
    const body = rows.map(([index, row]) => {
      const object = row !== null && typeof row === "object";
      return [
        String(index),
        ...chosen.map((key) => object && key in row ? tableCell(row[key]) : ""),
        ...(values ? [object ? "" : tableCell(row)] : []),
      ];
    });
    const widths = header.map((title, index) => Math.max(title.length, ...body.map((cells) => cells[index].length)));
    const rule = (left, middle, right) => left + widths.map((width) => "─".repeat(width + 2)).join(middle) + right;
    const line = (cells) => "│" + cells.map((cell, index) => " " + cell.padEnd(widths[index]) + " ").join("│") + "│";
    return [rule("┌", "┬", "┐"), line(header), rule("├", "┼", "┤"), ...body.map(line), rule("└", "┴", "┘")].join("\n");
  }

  function elapsed(start) {
    const ms = now() - start;
    return ms >= 1000 ? (ms / 1000).toFixed(3) + "s" : ms.toFixed(3) + "ms";
  }

  function createConsole(text) {
    let prefix = "";
    const counts = new Map();
    const timers = new Map();
    const print = (line) => text(prefix ? indent(line, prefix) : line);
    const log = (...values) => print(format(values));
    const label = (value) => value === undefined ? "default" : String(value);
    return Object.freeze({
      log,
      info: log,
      warn: log,
      error: log,
      debug: log,
      trace(...values) {
        const frames = located(String(new Error().stack ?? "")).split("\n").filter((line) => /^\s+at /.test(line)).slice(1);
        print(["Trace" + (values.length ? ": " + format(values) : ""), ...frames].join("\n"));
      },
      dir(value, options) {
        const depth = options?.depth === null ? Infinity : typeof options?.depth === "number" ? options.depth : 2;
        print(isError(value) ? errorText(value) : inspect(value, depth));
      },
      dirxml: log,
      table(data, columns) {
        if (data === null || typeof data !== "object") return log(data);
        print(tableText(data, columns));
      },
      assert(condition, ...values) {
        if (condition) return;
        if (typeof values[0] === "string") values[0] = "Assertion failed: " + values[0];
        else values.unshift("Assertion failed");
        log(...values);
      },
      count(name) {
        const key = label(name);
        const count = (counts.get(key) ?? 0) + 1;
        counts.set(key, count);
        print(key + ": " + count);
      },
      countReset(name) {
        const key = label(name);
        if (!counts.delete(key)) print("Warning: Count for '" + key + "' does not exist");
      },
      group(...values) {
        if (values.length) log(...values);
        prefix += "  ";
      },
      groupCollapsed(...values) {
        if (values.length) log(...values);
        prefix += "  ";
      },
      groupEnd() {
        prefix = prefix.slice(2);
      },
      time(name) {
        const key = label(name);
        if (timers.has(key)) return print("Warning: Label '" + key + "' already exists for console.time()");
        timers.set(key, now());
      },
      timeLog(name, ...values) {
        const key = label(name);
        if (!timers.has(key)) return print("Warning: No such label '" + key + "' for console.timeLog()");
        print(key + ": " + elapsed(timers.get(key)) + (values.length ? " " + format(values) : ""));
      },
      timeEnd(name) {
        const key = label(name);
        if (!timers.has(key)) return print("Warning: No such label '" + key + "' for console.timeEnd()");
        print(key + ": " + elapsed(timers.get(key)));
        timers.delete(key);
      },
      clear() {},
    });
  }

  let pumped = false;
  const ensurePump = () => {
    if (!pumped) {
      pumped = true;
      pump();
    }
  };

  function setTimeout(callback, delay, ...args) {
    if (typeof callback !== "function") throw "setTimeout expects a function callback";
    ensurePump();
    const id = nativeSetTimeout(Number(delay));
    timers.set(id, () => {
      try {
        callback(...args);
      } catch (error) {
        uncaught(error, false);
      }
    });
    return id;
  }

  function clearTimeout(value) {
    if (value === null || value === undefined) return;
    let id;
    try {
      id = Number(value);
    } catch {
      throw "clearTimeout expects a numeric timeout id";
    }
    if (!Number.isFinite(id) || id <= 0) return;
    id = Math.trunc(id);
    timers.delete(id);
    nativeClearTimeout(id);
  }

  async function pump() {
    for (;;) {
      const event = await nativeNext();
      if (event === null) {
        settle();
      } else if (typeof event === "number") {
        const fire = timers.get(event);
        timers.delete(event);
        if (fire) fire();
      } else if (Array.isArray(event)) {
        for (const reason of event) uncaught(reason, true);
      } else {
        let ok = event.ok;
        let value;
        try {
          value = jsonParse(event.value);
          if (!ok) value = toolFailure(event.name, value);
        } catch (error) {
          ok = false;
          value = error;
        }
        nativeSettle(event.id, value, ok);
      }
    }
  }

  const ignore = () => {};
  const prepareCell = function (definitionsJson) {
    let parsedDefinitions;
    let declaredSet;
    let descriptions;
    let schemas;
    let readerResolved = false;
    let reader;
    const getDefinitions = () => {
      if (parsedDefinitions === undefined) {
        const raw = definitionsJson !== undefined ? definitionsJson : nativeCatalog(2);
        parsedDefinitions = raw ? jsonParse(raw) : [];
      }
      return parsedDefinitions;
    };
    const isDeclared = (name) => {
      if (declaredSet === undefined) {
        declaredSet = new Set();
        const defs = getDefinitions();
        for (let i = 0; i < defs.length; i++) declaredSet.add(defs[i].name);
      }
      return declaredSet.has(name);
    };
    const getReader = () => {
      if (!readerResolved) {
        readerResolved = true;
        reader = getDefinitions().find((definition) => typeof definition.image_reader === "string");
      }
      return reader;
    };
    const stored = new Map();
    let ended = false;
    let threw = false;
    let thrown;
    const end = () => {
      if (ended) {
        if (failure !== undefined) nativeSettled(failure);
        return;
      }
      ended = true;
      nativeSettled(failure);
    };
    const finish = (promise) => new Promise((resolve) => {
      settle = resolve;
      stopCell = end;
      promise.then(end, (error) => {
        if (ended) return;
        ended = true;
        threw = true;
        thrown = error;
        resolve();
      });
    });
    const invokeTool = (name, input, host) => {
      ensurePump();
      if (input === undefined) return nativeTool(name, undefined, host);
      const p = nativeTool(name, input, host);
      if (p !== undefined) return p;
      const encodedInput = jsonStringify(input);
      if (typeof encodedInput !== "string") throw new TypeError("argument 1 must be a string");
      return nativeTool(name, encodedInput, host, true);
    };
    const invokeToolSync = (name, input, host) => {
      ensurePump();
      let reply = input === undefined
        ? nativeSyncTool(name, undefined, host)
        : nativeSyncTool(name, input, host);
      if (reply === undefined) {
        const encodedInput = jsonStringify(input);
        if (typeof encodedInput !== "string") throw new TypeError("argument 1 must be a string");
        reply = nativeSyncTool(name, encodedInput, host, true);
      }
      const value = jsonParse(reply.value);
      if (!reply.ok) throw toolFailure(name, value);
      return value;
    };
    const callHost = (name, input) => invokeTool(name, input, true);
    const callHostSync = (name, input) => invokeToolSync(name, input, true);
    const unavailable = async (name) => {
      const error = new Error(
        'TOOL_NOT_AVAILABLE: Tool "' + name + '" is not available in this Code Mode execution. Check ALL_TOOLS for callable names. A tool exposed directly by the host may need to be called through its direct tool entry instead.'
      );
      error.code = "TOOL_NOT_AVAILABLE";
      error.tool = name;
      throw error;
    };
    const fnCache = Object.create(null);
    const getToolFn = (name) => {
      let fn = fnCache[name];
      if (fn !== undefined) return fn;
      if ((name in Object.prototype || name === "toJSON") && !isDeclared(name)) {
        fn = () => {
          const p = unavailable(name);
          p.catch(ignore);
          return p;
        };
      } else {
        fn = (input) => {
          try {
            ensurePump();
            if (input === undefined) return nativeTool(name, undefined, false);
            const p = nativeTool(name, input, false);
            if (p !== undefined) return p;
            const encodedInput = jsonStringify(input);
            if (typeof encodedInput !== "string") throw new TypeError("argument 1 must be a string");
            return nativeTool(name, encodedInput, false, true);
          } catch (error) {
            const p = Promise.reject(error);
            p.catch(ignore);
            return p;
          }
        };
      }
      fnCache[name] = fn;
      return fn;
    };
    const missingTools = new Proxy(Object.create(null), {
      get(_, name) {
        if (typeof name !== "string" || name === "then") return undefined;
        const fn = getToolFn(name);
        Object.defineProperty(tools, name, {
          value: fn,
          enumerable: false,
          configurable: true,
          writable: false,
        });
        return fn;
      },
    });
    const tools = Object.create(missingTools);

    function text(value) {
      nativeText(stringify(value));
    }

    function notify(value) {
      const notification = stringify(value);
      if (!notification.trim()) throw "notify expects non-empty text";
      nativeNotify(notification);
    }

    function readImagePath(imgReader, path, detail) {
      const readerArgs = { [imgReader.image_reader]: path };
      if (imgReader.tool_name === "view_image" && typeof detail === "string") {
        const normalized = detail.toLowerCase();
        if (normalized === "high" || normalized === "original") {
          readerArgs.detail = normalized;
        }
      }
      return invokeToolSync(imgReader.tool_name, readerArgs, false);
    }

    function expandImageInput(value, detail, imgReader) {
      if (Array.isArray(value?.content)) value = value.content;
      if (Array.isArray(value)) {
        const items = [];
        for (let i = 0; i < value.length; i++) {
          const expanded = expandImageInput(value[i], detail, imgReader);
          for (let j = 0; j < expanded.length; j++) items.push(expanded[j]);
        }
        return items;
      }
      if (imgReader) {
        if (typeof value === "string" && value && !/^(data|https?):/i.test(value)) {
          return expandImageInput(readImagePath(imgReader, value, detail), detail, null);
        }
        if (value && typeof value === "object") {
          const candidate =
            typeof value.path === "string"
              ? value.path
              : typeof value.file_path === "string"
                ? value.file_path
                : typeof value.image_url === "string" && !/^(data|https?):/i.test(value.image_url)
                  ? value.image_url
                  : null;
          if (candidate) {
            const effectiveDetail = detail ?? value.detail;
            return expandImageInput(readImagePath(imgReader, candidate, effectiveDetail), effectiveDetail, null);
          }
        }
      }
      return [normalizeImage(value, detail)];
    }

    function image(value, detail) {
      const imgReader = getReader();
      if (Array.isArray(value) && !value.length) throw "image expects at least one image item in an array";
      const items = expandImageInput(value, detail, imgReader);
      if (!items.length) throw "image expects at least one image item in an array";
      for (let i = 0; i < items.length; i++) nativeContent(jsonStringify(items[i]));
    }

    function audio(value) {
      nativeContent(jsonStringify(normalizeAudio(value)));
    }

    function generatedImage(value) {
      for (const item of generatedImageItems(value)) {
        nativeContent(jsonStringify(item));
      }
    }

    function store(key, value) {
      const normalizedKey = storageKey(key, "store");
      const [, normalizedValue, encoded] = storeSnapshot(normalizedKey, value);
      nativeStore(normalizedKey, encoded);
      stored.set(normalizedKey, normalizedValue);
    }

    function load(key) {
      const normalizedKey = storageKey(key, "load");
      if (stored.has(normalizedKey)) return cloneValue(stored.get(normalizedKey));
      const encoded = nativeLoad(normalizedKey);
      return encoded === undefined ? undefined : jsonParse(encoded);
    }

    function yield_control() {
      nativeYield();
    }

    function exit() { nativeExit(failure); }

    const describe = (index) => (descriptions ??= jsonParse(nativeCatalog(0)))[index];
    let allTools;
    const getAllTools = () => {
      if (allTools === undefined) {
        allTools = Object.freeze(getDefinitions().map((tool, index) => {
          return Object.freeze(Object.defineProperty({ name: tool.name }, "description", {
            enumerable: true,
            get: () => describe(index),
          }));
        }));
      }
      return allTools;
    };
    function toolSchema(name) {
      if (typeof name !== "string" || !name) {
        throw "toolSchema expects a non-empty tool name";
      }
      const defs = getDefinitions();
      const index = defs.findIndex((tool) =>
        tool.name === name || tool.tool_name === name
      );
      if (index < 0) return undefined;
      schemas ??= jsonParse(nativeCatalog(1));
      const [inputSchema, outputSchema] = schemas[index];
      return cloneValue({
        inputSchema: inputSchema ?? null,
        outputSchema: outputSchema ?? null,
      });
    }
    const parseCopyTarget = (spec, label) => {
      if (typeof spec === "string") {
        const trimmed = spec.trim();
        if (!trimmed) {
          throw new TypeError(`copy ${label} must be non-empty`);
        }
        const colon = trimmed.indexOf(":");
        if (colon > 1 && !trimmed.startsWith("/") && !trimmed.startsWith(".")) {
          const hand = trimmed.slice(0, colon);
          const path = trimmed.slice(colon + 1);
          if (path && /^[A-Za-z0-9._-]+$/.test(hand)) {
            return { hand, path };
          }
        }
        return { hand: null, path: trimmed };
      }
      if (spec && typeof spec === "object" && typeof spec.path === "string" && spec.path.trim()) {
        return {
          hand: typeof spec.hand === "string" && spec.hand.trim() ? spec.hand.trim() : null,
          path: spec.path,
        };
      }
      throw new TypeError(`copy ${label} must be "path", "hand:path", or { hand?, path }`);
    };
    const copy = (from, to) => {
      let src;
      let dst;
      if (to === undefined && from && typeof from === "object" && ("from" in from || "to" in from)) {
        src = parseCopyTarget(from.from, "from");
        dst = parseCopyTarget(from.to, "to");
      } else {
        src = parseCopyTarget(from, "from");
        dst = parseCopyTarget(to, "to");
      }
      return callHost("__nanocode_copy", {
        from_hand: src.hand,
        from_path: src.path,
        to_hand: dst.hand,
        to_path: dst.path,
      });
    };
    const cellGlobals = {
      tools,
      toolSchema,
      text,
      image,
      audio,
      generatedImage,
      notify,
      store,
      load,
      copy,
      yield_control,
      exit,
      setTimeout,
      clearTimeout,
    };
    const defineGlobals = (globals) => {
      for (const name of Object.keys(globals)) {
        Object.defineProperty(globalThis, name, {
          value: globals[name],
          writable: true,
          configurable: true,
          enumerable: false,
        });
      }
    };
    defineGlobals(cellGlobals);
    Object.defineProperty(globalThis, "ALL_TOOLS", {
      configurable: true,
      enumerable: false,
      get: getAllTools,
      set(value) {
        Object.defineProperty(globalThis, "ALL_TOOLS", {
          value,
          writable: true,
          configurable: true,
          enumerable: false,
        });
      },
    });
    let consoleObj;
    Object.defineProperty(globalThis, "console", {
      configurable: true,
      enumerable: false,
      get() {
        return consoleObj ??= createConsole(text);
      },
      set(value) {
        Object.defineProperty(globalThis, "console", {
          value,
          writable: true,
          configurable: true,
          enumerable: false,
        });
      },
    });
    if (preludeSource && preludeAtSetup) {
      defineGlobals(preludeSource(tools, callHost, callHostSync) ?? {});
      if (!nativeQuiet()) throw new Error("the prelude left work queued");
    }
    return async function runCell(source) {
      stopCell = end;
      try {
        if (preludeSource && !preludeAtSetup) {
          defineGlobals(preludeSource(tools, callHost, callHostSync) ?? {});
        }
        let script;
        if (typeof source === "function") {
          script = source;
        } else if (typeof source === "string") {
          script = new AsyncFunction('"use strict";' + source);
        } else {
          throw source;
        }
        const p = script();
        if (pumped) {
          await finish(p);
        } else {
          await p;
        }
        if (threw) throw thrown;
        return failure;
      } catch (error) {
        return failure ?? thrownText(error);
      }
    };
  };
  return prepareCell(definitionsJson);
})
