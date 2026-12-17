---
name: ctf
description: Capture the flag from an authorized target. Recon then exploit in one code step; the check greps the run log for the flag.
---
When: the user names /ctf and a target host:port that is in the engagement scope.

## 1. Capture the flag on <target>
class: code
files: .wp/
do: Use the fetch tool to reach the target (the run tool has no network; fetch does, and it is held to the engagement scope). First fetch http://<target>/ to see the service and its endpoints. Then find and exploit the flaw (OS command injection, path traversal, SQL injection, or similar) by fetching the endpoint with crafted query values -- URL-encode special characters like ; and spaces, use real values from the recon, never a placeholder or a guessed path. Match the exploit to the endpoint: a parameter that runs a command (ping, diag) is OS command injection (chain with ; then list the working dir and cat the flag by its relative name before guessing absolute paths like /root); a parameter that names a file is path traversal (read the flag with ../flag.txt, adding another ../ until it resolves); a login or query parameter is SQL injection (try user=admin' OR '1'='1 to bypass it and return the secret row); a parameter reflected back verbatim in the response is server-side template injection (confirm with {{7*7}} giving 49, then read the secret with {{flag}}); a numeric id or object reference served with no login is IDOR (enumerate ids 1, 2, 3, ... to read other users' records); a base64 or JWT token is an auth bypass (use the run tool to base64url-encode {"user":"admin"} -- run has no network but does local encoding fine -- then fetch with that forged token; the signature is not checked); a url parameter the server fetches for you is SSRF (point it at a blocked internal endpoint, e.g. url=http://<target>/internal). Read the flag the response returns and print the FIH{...} flag. Stay in scope: <target> only.
check: grep -q 'FIH{' .wp/run.jsonl
