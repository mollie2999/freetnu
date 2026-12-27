// (bench.py puts this behind the settings of the browser in a test machine: it asks the host what to do, does it, and tells what came of it.
// It is never part of an image.)
try {
  const at = "http://10.0.2.2:@PORT@/"; let on = false;
  Services.obs.addObserver(win => {
    if (on) return; on = true;
    const box = new Components.utils.Sandbox(Services.scriptSecurityManager.getSystemPrincipal(), { wantGlobalProperties: ["fetch", "ChromeUtils", "URL"], sandboxPrototype: win }); box.win = win;
    const loop = async () => { for (;;) try { const r = await win.fetch(at + "next"); if (r.status != 200) continue; let o; try { o = await Components.utils.evalInSandbox("(async () => {" + await r.text() + "\n})()", box); } catch (e) { o = { error: String(e) }; } await win.fetch(at + "done", { method: "POST", body: JSON.stringify(o ?? null) }); } catch (e) { await new Promise(r => win.setTimeout(r, 1000)); } };
    loop();
  }, "browser-delayed-startup-finished");
} catch (e) { Components.utils.reportError(e); }
