# Local Health Capture

Load this folder through **Load unpacked** in the extensions page of Chrome or Edge with Developer mode enabled. Open `http://127.0.0.1:PORT/health` on your own local HTTP service, using its explicit non-default port. Open the extension from that tab and select **Start**. Reload the selected tab to generate measurements. Reopen the extension, select **Stop**, then select **Export HAR**.

Capture is limited to up to 128 top-level `GET` and `HEAD` navigations at the selected tab's exact health address. Paths other than `/health`, queries, fragments, other ports, other tabs, and redirects are excluded. Closing the selected tab ends capture. Captures expire at browser shutdown, and starting another capture replaces the previous one.

The export is a minimal HAR-shaped file for the Home AI browser diagnostics command. It contains elapsed time, method, and status code for each observation. A fixed loopback address marks the destination type, so the real port and path stay out of the file. The extension neither issues requests nor reads headers, cookies, or bodies. Browser-handled in-memory loads can be absent from network observations.

[Chrome webRequest documentation](https://developer.chrome.com/docs/extensions/reference/api/webRequest) and [Chrome session storage documentation](https://developer.chrome.com/docs/extensions/reference/api/storage) describe the APIs used here.
