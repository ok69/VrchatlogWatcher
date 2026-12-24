# Real-browser client smoke (v0.2 review branch)

This is complementary to the Rust binary's two-WebSocket integration test and any Node/mock DOM tests. It runs the actual unmodified `src/relay.html` in a disposable headless Chromium-family browser with its real WindowProxy, browsing context, popup/navigation behavior, session storage and WebSockets.

```powershell
node --experimental-websocket tests/relay_browser_smoke.mjs --transport-only
node --experimental-websocket tests/relay_browser_smoke.mjs
```

Windows uses the installed Edge (or Chrome) executable; an explicit installed test executable can be set as `RELAY_TEST_BROWSER`. The runner creates a separate temporary profile, loopback-only ephemeral servers and DevTools port, and closes the disposable browser on exit. No signed-in browser profile, VRChat log, external video/audio or external site is used. Fixture targets are inert local text responses. The Node stub is deliberately **not** a replacement for the Rust server or its authentication tests. No change was made to the production relay protocol or client source.

Scopes:

1. Actual manual button click creates a local viewing tab and reports manual ownership.
2. Second management page lacks the reference and cannot automatically create a target without permission.
3. The first management page's actual WebSocket disconnect/reconnect preserves the viewing WindowProxy and advertises it. A stale snapshot does not replace the newer displayed URL, and requested navigation uses the same browser target ID.
4. A cross-origin local response with Cross-Origin-Opener-Policy isolates its opener; once the actual document reports a null opener, the next automatic request reports target_lost, even if allow_new is true. It does not create a new target.
5. Manual recovery creates or reaches a viewing target. Reloading the management document loses the old in-memory reference; session storage prevents automatic replacement even when allowed to open a new target.

The test does **not** assert that the Rust server will choose the correct recipient (its separate real two-client integration covers that), that any real video plays, or that Windows WASAPI controls a physical session. Browser focus/popup policy in a user's regular interactive profile remains a separate acceptance condition. It adds no ACK, resend, driver-generation or feature negotiation.

Implementation references: [CDP Target](https://chromedevtools.github.io/devtools-protocol/tot/Target/), [CDP Input](https://chromedevtools.github.io/devtools-protocol/tot/Input/), [isolated remote debugging profile](https://developer.chrome.com/blog/remote-debugging-port), [headless debugger port](https://developer.chrome.com/docs/automation-and-testing/debug-headless).

Local Linux preflight: Node v24.24.0 script syntax and actual local WebSocket transport self-test passed against an exact relay.html blob `1c5da1d6a9bcdf8e8667bc13741577227917a368` from head `8f35cb4ea24c229e1ef03af13a14d4943d07de4e`. Actual browser local execution could not start because the installed Chromium launch wrapper referenced a missing browser executable. The Windows Actions job is the actual-browser verification; until it runs, no actual browser pass is claimed.
