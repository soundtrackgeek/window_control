## Development Workflow

**IMPORTANT**: After any code change, bug fix, or feature addition/removal, you MUST complete all of these steps:

1. **Update README.md** if the change affects:
   - Usage examples or commands
   - Installation instructions
   - Configuration options
   - Available features

2. **Update CHANGELOG.md**:
   - Add new version number following semantic versioning (MAJOR.MINOR.PATCH)
   - Add entry under appropriate category (Added, Changed, Fixed, Removed)
   - Include date in format YYYY-MM-DD

3. **Run the tests**:
   - Run `cargo test --workspace` after updating the version, README.md and CHANGELOG.md, and before committing
   - All tests must pass. `version_sync` fails if the README "Features" heading or the latest CHANGELOG entry does not match the version in `Cargo.toml`

4. **Clean up build files**:
   - Once the tests pass and you are done building, run `cargo clean --workspace --profile dev`. It removes this project's own debug and test artifacts (about 1.6 GB) and keeps the compiled dependencies, which take minutes to rebuild
   - Do not run a plain `cargo clean` or `cargo clean --release`, and do not delete `target\release`: the installed host, tray and shortcuts run from there
   - Delete any temporary files you created yourself (logs, scripts, test output), in the repository or in `%TEMP%`. Leave files you did not create

5. **Commit and push changes**:
   - Use `git add` to stage all modified files (README.md, CHANGELOG.md, and code files)
   - Create descriptive commit message following existing style
   - Push to remote repository with `git push`