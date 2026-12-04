# Karst SQL VS Code Extension

Connects `.ksql` and `.sql` files in workspaces containing `karst.toml` to `karst lsp` over stdio (diagnostics, formatting, hover, go-to-definition, completion, references, rename, workspace/document symbols, code actions, semantic tokens, signature help, folding ranges, and macro parameter inlay hints).

## Local Development

```sh
cd editors/vscode
npm install
npm run compile
```

Then press **F5** in VS Code to launch an Extension Development Host, or package with `npx @vscode/vsce package`.

If `karst` is not on your `$PATH`, set `"karst.serverPath": "/path/to/karst"` in VS Code settings.
