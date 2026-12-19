# supertree site

Static landing page and documentation for supertree: https://nekoresearch.com/supertree

## Files

- `index.html` — landing page with bento workflow cards, benchmarks, and an agent skill install card.
- `docs/index.html` — field manual with installation, quick start, benchmarks, commands, agent skill installation (`npx skills add NekoResearch/supertree` and a copyable agent prompt), agent hooks, lifecycle, checkpoints, refresh, maintenance, platforms, limits, DST stability, and troubleshooting.
- `assets/style.css` — shared monochrome design tokens, bento grid, docs layout, code blocks, and responsive rules.
- `assets/app.js` — copy buttons and active docs-section highlighting.

## Preview locally

```sh
python3 -m http.server 4178 --directory site
# open http://localhost:4178/
```

The site has no build step and no npm dependencies. Fonts load from Google Fonts with system fallbacks.
