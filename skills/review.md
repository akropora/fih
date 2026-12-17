---
name: review
description: Find bugs in the named files. Read only; the answer is a list of bugs.
---
When: the user names /review and one or more files.

## 1. Review <files>
class: plan
files: <files>
do: Read <files>. List each bug: file:line, what is wrong, and the fix in one line. Only real bugs, not style. If there is no bug, say "No bugs found".
check: test -s .wp/1.out
