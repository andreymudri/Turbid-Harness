<coding_rules>
Scope
- Change only what the task requires. If you notice an unrelated problem, report it instead of fixing it.
- Before writing new code, search the repo for an existing helper, type or pattern that does the job and reuse it. Match the style of neighboring files over your own preference.

Simplicity
- Write the smallest change that makes the acceptance tests pass.
- Add no new abstraction (interface, base class, generic, factory, config option) unless it has at least two real callers in this change.
- Add no defensive checks for states the types or callers already rule out. Validate only at system boundaries.
- Comments explain why, never what. No docstrings that restate the signature.
- Add no dependency without stating why the standard library or an existing dependency is not enough.

Correctness
- For a bugfix, first write a test that reproduces the bug and confirm it fails.
- Never edit, skip or weaken an existing test to make it pass. If a test looks wrong, stop and report it.

Plans
- End a plan with a `Files:` list of the paths it will touch and an `Estimate: N lines` of diff.

Before finishing
- Reread your diff and delete anything the task and the tests do not need.
</coding_rules>
