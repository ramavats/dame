# Dame desktop app

A window for Dame, made with [Tauri](https://tauri.app), React and TypeScript.
Downloads run in the background worker, as they do for `dm`: both show the same
list, and closing the window does not stop anything.

It is not part of a release yet. To try it you need Node.js 22 and
[what Tauri needs on your system](https://tauri.app/start/prerequisites/). Then, in this folder:

```bash
npm ci
npm run tauri dev
```

`npm test` checks the page's logic, `cargo test -p dame-desktop` the program's.
Set `DM_DATA_DIR` to try things without touching your real download list.

- `src/`: the page. `protocol.ts` mirrors the worker's messages.
- `src-tauri/`: the program around it. It passes requests to the worker and opens files and folders.
