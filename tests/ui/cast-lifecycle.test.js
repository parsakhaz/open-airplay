const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const vm = require("node:vm");

function panel() {
  const events = {}, timers = new Map(), requests = [], commands = [];
  const field = { addEventListener() {}, classList: { toggle() {} } };
  const container = {
    querySelector: () => field, querySelectorAll: () => [],
    addEventListener(name, fn) { events[name] = fn; },
  };
  const window = { __TAURI__: {
    core: { async invoke(cmd, args) { commands.push(cmd); if (cmd === "sender_send") requests.push(args.command.id); } },
    event: { async listen(name, fn) { events[name] = fn; } },
    webview: { getCurrentWebview: () => ({ async onDragDropEvent() { throw new Error("unavailable"); } }) },
  } };
  vm.runInNewContext(fs.readFileSync(require.resolve("../../ui/cast.js"), "utf8"), {
    window, CastPairing: require("../../ui/cast-pairing.js"),
    setTimeout(fn, ms) { timers.set(ms, fn); return ms; },
    clearTimeout(ms) { timers.delete(ms); },
  });
  const cast = window.OapCast;
  cast.mount(container);
  cast.show({ identifier: "tv", name: "Den" });
  return {
    cast, commands,
    start() {
      field.value = "https://example.org/song.mp3";
      events.click({ target: { closest: () => ({ dataset: { castAction: "cast" } }) } });
      const id = requests.at(-1);
      return (event = "playing", code) => events["sender-event"]({ payload: { id, event, code } });
    },
    expire(ms) { timers.get(ms)(); },
  };
}

test("a late playing event cannot revive a timed-out cast or replace its retry", () => {
  const { cast, start, expire } = panel();
  const late = start();
  expire(18000);
  late();
  assert.equal(cast.isActive("tv"), false);
  const playing = start();
  late();
  assert.equal(cast.rowStatus("tv").kind, "busy");
  playing();
  assert.equal(cast.rowStatus("tv").short, "Playing");
});

test("playing during or after the stop fallback leaves the device stopped", async () => {
  const { cast, start, expire } = panel();
  const playing = start();
  playing();
  await cast.stop("tv");
  playing();
  expire(3000);
  playing();
  assert.equal(cast.isActive("tv"), false);
});

test("stopping while connecting retires a late pairing request", async () => {
  const { cast, commands, start } = panel();
  const reply = start();
  await cast.stop("tv");
  reply("error", "needs_pairing");
  assert.deepEqual(commands, ["sender_send", "sender_stop"]);
  assert.equal(cast.isActive("tv"), false);
  assert.equal(cast.rowStatus("tv"), null);
});
