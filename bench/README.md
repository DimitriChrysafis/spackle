# Bug-fix benchmark

Each task has a repository fixture, a prompt, and a check command. The prompt identifies the failing tests and leaves the cause for the model to find. Spackle copies the fixture into a temporary directory for each run. It compares protected files against the originals, restores them, and runs the check. A passing check only counts if the protected files survived grading unchanged.

Inspect the protected paths before running a suite. Evaluation automatically approves tools and executes the fixture's checks on your machine. Use a disposable environment for untrusted code.

```sh
spackle eval --tasks bench/tasks-hard --list-protected
spackle eval --tasks bench/tasks-hard --runs 3 --model my-model
```

## Recorded runs

![Solved tasks on the hard suite](../images/hard-suite.png)

Each setting ran three times per task, for 63 attempts. The [local Qwen3.8-27B run](results/hard-splash-27b.json) solved 47 on its first pass and 58 after rerunning 12 attempts that stalled on Metal. [GPT-5 mini](results/hard-gpt-5-mini.json) solved 60 and [GPT-4o mini](results/hard-gpt-4o-mini.json) solved 12. Files marked `pre-tamper-check` used the earlier grader and can include solutions that changed tests.
