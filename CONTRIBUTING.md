# Contributing

## Commit messages

We use [Conventional Commits](https://www.conventionalcommits.org/):

```
<type>(<scope>): <short summary>
```

Types: `feat`, `fix`, `test`, `docs`, `perf`, `refactor`, `build`, `ci`, `chore`.
Scopes: `storage`, `txn`, `sql`, `index`, `cli`, `server`.

Examples:

- `feat(storage): add pread-based pager`
- `test(storage): property test B+ tree against BTreeMap`
- `perf(storage): compare mmap and pread page reads`

## Before you push

```
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```
