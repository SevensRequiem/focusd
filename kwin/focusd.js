function report(w) {
  if (!w || !(w.pid > 0)) return;
  callDBus("moe.requiem.Focusd", "/moe/requiem/Focusd", "moe.requiem.Focusd1",
           "WindowActivated", w.pid, w.resourceClass);
}
workspace.windowActivated.connect(report);
report(workspace.activeWindow);
