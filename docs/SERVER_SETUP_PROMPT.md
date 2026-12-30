# Setup prompt for an AI agent: ICARUS server

Give this to your coding agent (Claude Code, Codex, Cursor or another agent with a shell) on the machine
that will run the ICARUS server. The person who runs the server chooses the answers; the agent does not.

---

Set up an ICARUS memory server on this machine. ICARUS is open source and self-hosted: there is no
hosted service to sign up for. Work in steps, and stop to ask me at each marked decision.

1. Check the CLI: run `icarus --version`. It must print 0.4.0 or later. If `icarus` is missing, install it
   with the installer from the README, then open a new terminal. Do not install from any other source.
2. Keys: if `icarus key show` says there are no keys, ask me which key source to use (keychain,
   keyfile or passphrase; the README table explains each). Then run `icarus init` with my choice.
   Show me the root fingerprint it prints and ask me to keep it somewhere other than this machine.
   Never choose the key source for me, never write a passphrase or key file into a repository or a log.
3. Server: ask me for the tenant name (`--org`) and the address the server must answer on. If I do not
   have a certificate, the setup makes a self-signed one: tell me clients must then be given that
   certificate file. Run `icarus server setup --org <name> --host <address>` and let it start the server,
   or use `--no-start` if I want to start it myself later.
   If an earlier setup was interrupted, do not run it again blindly: ask me first. The recovery (move both
   files in the server's `tls` folder aside, then run setup again) is in `RELEASE-0.4.0.md`, section 5.
   If `<address>` is `::1`, the self-signed certificate does not list it: give a certificate that lists it
   (`--cert` and `--key`), or use `127.0.0.1`. This limit is accepted for 0.4.0 and is planned for 0.4.1, as is
   the mismatched-pair case in step 3's recovery note (`RELEASE-0.4.0.md`, section 5).
4. Token: the setup prints one token. Give it to me once, in this chat, and do not write it to a file,
   a log or a repository. Tell me it expires in 90 days and can be revoked with
   `icarus server token revoke <id>`.
5. Check: from this machine run `curl --cacert <certificate> https://<address>:8443/health`. It should
   answer `{"service":"icarus-server","ok":true}`. curl needs OpenSSL 3.5 or newer for the hybrid key
   exchange; if your curl is older, use Node 22 or newer instead. Report what you saw.
6. Stop there. Do not create memories, graphs or tasks unless I ask. Do not open the port to the internet
   without a firewall in front of it; say so if I ask you to.

Report at the end: the version, the address, the certificate used, the tenant, whether /health answered,
and anything you could not do, in plain words.
