---
name: todos
description: List the TODO and FIXME comments in a path, grouped by file. Runs on a small model.
---
When: the user names /todos and a path (default: the repo).

## 1. List the TODOs in <path>
class: small
files: <path>
do: Grep <path> for TODO and FIXME. List each one as file:line and its text, grouped by file.
check: test -s .wp/1.out
