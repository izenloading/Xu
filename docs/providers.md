# Models and provider adapters

Use `xu --list-models openai` to inspect a catalog without signing in. Select a model with `--model provider/id` or use `/model` in the terminal. `/login` offers the methods available for the selected provider. Local Chat Completions endpoints use `--local-port PORT --model local/ID`. For provider-specific environment variables, credentials and settings, see the [configuration guide](guide.zh-CN.md).

The embedded catalog comes from [pi 1.10.0](https://github.com/earendil-works/pi/tree/23b38e60d3506a7fefc2b31db65e680f4d7a8350). It includes 1,693 chat models from 43 cloud providers. Xu implements the request adapters in Rust. Node.js is only needed by the optional maintenance scripts.

Catalog membership describes metadata. Request parity checks use simulated credentials and loopback captures. Neither guarantees access, account eligibility, a particular price, a working subscription, or availability of a remote model. Review provider terms and client registrations before distributing a build that offers subscription sign-in. Google AI Ultra needs a desktop client configured with `XU_GOOGLE_CLIENT_ID` and `XU_GOOGLE_CLIENT_SECRET`. The previous `XAYA_GOOGLE_CLIENT_ID` and `XAYA_GOOGLE_CLIENT_SECRET` pair still works when neither Xu variable is set.

## Example gateway

Place a trusted `models.json` in the private home. Use your real gateway, model ID and environment variable. Review the destination before trusting it with an API key.

```json
{
  "providers": {
    "team": {
      "baseUrl": "https://gateway.example.com/v1",
      "api": "openai-completions",
      "apiKey": "$TEAM_API_KEY",
      "models": [{"id": "coder", "name": "Team Coder", "contextWindow": 32768, "maxTokens": 4096}]
    }
  }
}
```

## Reproduce the catalog and comparisons

From the repository root with Node.js 22.19 or later, install the two version-matched reference packages in a temporary directory. Synchronization rewrites `src/catalog.json`, so review its diff. Keep [the attribution](../NOTICE.md) in sync when updating versions.

```sh
work=$(mktemp -d)
npm install --prefix "$work" --ignore-scripts @earendil-works/pi-ai@1.10.0 @earendil-works/pi-coding-agent@1.10.0
pi_packages="$work/node_modules/@earendil-works"
node scripts/sync-pi-catalog.mjs "$pi_packages"
cargo build --release --locked
node scripts/check-pi-requests.mjs "$pi_packages" target/release/xu --all-models
node scripts/check-pi-requests.mjs "$pi_packages" target/release/xu --all-models --history
node scripts/check-pi-requests.mjs "$pi_packages" target/release/xu --all-models --image-history
```

After installing the packages, the comparison blocks external Node network calls and points the agent at a loopback server. Each scenario checks seven reasoning settings for each model. It compares normalized request bodies, route suffixes, query strings, selected headers and reported capabilities. Omit `--all-models` to group models by equivalent settings.
