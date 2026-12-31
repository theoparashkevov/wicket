# wicket website

Astro static site for `https://theoparashkevov.github.io/wicket/`.

## Local development

Requires Node >= 22.23.4 (CI uses Node 24).

```sh
cd gh-pages
npm install
npm run dev       # http://localhost:4321/wicket/
npm run build     # output in gh-pages/dist/
npm run preview
```

## Deployment

Deployed by `.github/workflows/gh-pages.yml` (GitHub Actions) on pushes to
`main` that touch `gh-pages/**` or the workflow itself. The workflow uploads
`gh-pages/dist` with `actions/upload-pages-artifact` and deploys with
`actions/deploy-pages`.

One-time GitHub repository setting: **Settings → Pages → Build and deployment →
Source = GitHub Actions**. There is no `gh-pages` output branch.

Internal Forgejo CI and releases live in `.forgejo/workflows/` and ignore
`gh-pages/` and `docs/` changes.
