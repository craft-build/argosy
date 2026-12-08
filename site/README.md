# Argosy website

The landing page is plain HTML and CSS. The documentation at `/docs/` is built
with mdBook from [`docs/src/`](docs/src/); `SUMMARY.md` defines the navigation.
The format specification and implementation notes are included from the
[repository's `docs/` directory](../docs/), so the site doesn't need separate
copies.

## Build and preview

From the repository root:

```sh
./site/build.sh
python3 -m http.server 8000 --bind 127.0.0.1 --directory site/_build
```

Open <http://127.0.0.1:8000/>. The build uses mdBook 0.5.3, downloading and caching
it in `site/.bin/` if the matching version isn't installed. Both the cache and the
generated site (`site/_build/`) are ignored by Git. Re-run the build after edits.

## Publish

In [Settings → Pages](https://github.com/craft-build/argosy/settings/pages), set
**Build and deployment → Source** to **GitHub Actions**. The
[`Pages` workflow](../.github/workflows/pages.yml) builds site and docs changes on
pull requests, and uploads and deploys `site/_build` on matching pushes to `main`.
You can also run **Pages** manually from `main` after enabling Pages.

The default URL is <https://craft-build.github.io/argosy/>. Use relative links
between pages and assets so the site also works under the `/argosy/` prefix.
