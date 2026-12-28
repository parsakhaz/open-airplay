// The app's preferences as the panel uses them (saved by the Rust side; read with get_prefs).
// Two ways to read them: at start a failure keeps the defaults so the panel still opens; after a
// change (a device added or removed by address) a failure is reported, so the user isn't shown a
// list that silently didn't update. Pure apart from `invoke`, so it runs under `node --test`.
(function (root) {
  const RELOAD_FAILED = "The device list didn't update. Go back to see it.";

  function createPrefs(invoke) {
    const values = { startAtLogin: false, addedDevices: [] };
    let saveRevision = 0;
    let listRevision = 0;
    const applyDevices = (p, revision) => {
      if (revision === listRevision) values.addedDevices = Array.isArray(p.added_devices) ? p.added_devices : [];
    };
    return {
      values,
      /** At start: a failure keeps the defaults. */
      async load() {
        const revision = ++listRevision;
        try {
          const p = await invoke("get_prefs");
          if (!saveRevision) values.startAtLogin = !!p.start_at_login;
          applyDevices(p, revision);
        } catch { /* keep defaults */ }
      },
      /** A device refresh can finish while a preference save is in flight. */
      async reload() {
        const revision = ++listRevision;
        try { applyDevices(await invoke("get_prefs"), revision); } catch { throw new Error(RELOAD_FAILED); }
      },
      /** Only the newest toggle can confirm the value or show a save error. */
      async savePrefs(startAtLogin) {
        const revision = ++saveRevision;
        const before = values.startAtLogin;
        values.startAtLogin = startAtLogin;
        try {
          const p = await invoke("set_prefs", { startAtLogin });
          if (revision !== saveRevision) return false;
          values.startAtLogin = !!p.start_at_login;
          return true;
        } catch (err) {
          if (revision !== saveRevision) return false;
          values.startAtLogin = before;
          throw err;
        }
      },
    };
  }

  /** The refresh the panel runs after adding or removing a device: a strict reload, then a redraw.
   *  A failed reload rejects (and draws nothing), so the caller shows it. */
  const refresher = (store, render) => async () => {
    await store.reload();
    render();
  };

  const api = { createPrefs, refresher, RELOAD_FAILED };
  if (typeof module !== "undefined" && module.exports) module.exports = api;
  else root.OapPrefs = api;
})(this);
