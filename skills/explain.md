---
name: explain
description: Explain how a part of the repo works. One small-model step per file, in parallel, then one summary.
---
When: the user names /explain and a part of the repo (files, a folder, or a feature).

One small step per file, at most 4. Then one summary step that needs them all.

## 1. Summarise <file>
class: small
files: <file>
do: Say what <file> does: its purpose, its main functions, and what it calls or reads.
check: test -s .wp/1.out

## <n>. How <part> works
class: plan
needs: <every earlier step>
files: <files>
do: From the summaries, explain how <part> works, in order: where it starts, what each file does, and how they connect. At most 15 lines.
check: test -s .wp/<n>.out
