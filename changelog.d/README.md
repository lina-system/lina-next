# Changelog fragments

For a user-visible change, add `changelog.d/<issue>.md`. Use the issue number as the file name.
Start the file with `### Added`, `### Changed`, `### Fixed` or `### Removed`.
Leave a blank line after the heading. Write one bullet per change and end each bullet with `(lina#<issue>)`.

For example, `changelog.d/42.md` could contain the following text.

```markdown
### Fixed

- The search box keeps your text when you switch tabs (lina#42)
```

Only the [release pull request](../docs/versioning.md#making-a-release) updates `CHANGELOG.md`.
