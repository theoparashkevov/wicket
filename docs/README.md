# docs

Static assets referenced by `README.md` (`assets/banner.svg`, `assets/logo.svg`).
These are not a GitHub Pages source.

- Website source: `/gh-pages/` (Astro).
- Website build/deploy: `.github/workflows/gh-pages.yml` (GitHub Actions only).
- Internal CI and releases: `.forgejo/workflows/` and `scripts/release.sh`
  (Forgejo Actions and local releases; unaffected by website changes).
