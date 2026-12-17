# kmp-lsp VS Code extension: development

`main` points at the bundled `dist/extension.js`, which is not checked in.
Before launching the extension from a checkout (F5 or `--extensionDevelopmentPath`):

```sh
cd contrib/vscode
npm ci   # or npm install
npm run build   # `npm run watch` rebuilds on change
```

`vsce package` runs the build automatically via `vscode:prepublish`.
