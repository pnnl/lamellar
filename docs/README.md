# Lamellar documentation site

Source of <https://pnnl.github.io/lamellar/>. GitHub Pages builds it from the `master` branch, `/docs` folder,
with its built-in Jekyll (no workflow). The theme is [just-the-docs](https://just-the-docs.com/), pinned in
`_config.yml`.

- Each page is a Markdown file with front matter (`title`, `nav_order`, and `parent` for pages under a section).
- Link between pages with relative `.md` links; link API items to docs.rs rather than repeating them.
- The latest release number is set once, as `lamellar_version` in `_config.yml`.
- Local preview (optional): `bundle install && bundle exec jekyll serve --baseurl /lamellar`.

Pages may be updated on `master` without a software release.
