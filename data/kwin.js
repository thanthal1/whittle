// Tells whittle which window is in use. KWin has no other way to ask.
function tell(window) {
    callDBus("org.whittle.Focus", "/org/whittle/Focus", "org.whittle.Focus", "InUse",
        window && window.pid > 0 ? String(window.pid) : "");
}
// The names before and since Plasma 6.
(workspace.windowActivated || workspace.clientActivated).connect(tell);
tell(workspace.activeWindow || workspace.activeClient);
