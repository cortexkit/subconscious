---
title: Company networks and antivirus programs
description: What happens when a program inspects your encrypted connections, what it can read of CortexKit, and how CortexKit uses a proxy.
---

Some antivirus programs, and many companies, open every encrypted connection, look inside, and close it again with a certificate of their own. CortexKit works there, as your browser does, when that certificate is on your computer's own list. The administrator or the antivirus program puts it there.

**Whoever runs such an inspection can read what CortexKit sends to the internet, and that includes your sign-ins.** With a sign-in or an API key, somebody can use the service it belongs to in your name. A company does this knowingly. At home it's usually an antivirus program that never said so, and there it's better to [exclude CortexKit](#exclude-cortexkit-from-the-inspection).

`ck setup` and `ck doctor` tell you when they notice an inspection.

## What can be read

These parts connect to the internet:

| Part | What an inspection can read |
|---|---|
| Model Runner | Everything your Fonsos send to a model and get back: your messages, files, pictures, the results of their tools, their answers and their thinking, and the sign-in or key you use at that model's provider. A model on your own computer isn't affected. |
| Third-Party Harnesses | The same for chats in Claude Code, Antigravity, OpenCode and Pi. When CortexKit downloads one of these programs, it can be read which one and which version. A changed download is refused. |
| Service Connections | Everything your Fonsos exchange with the services you connected, for example emails, calendar entries, issues, documents and search questions, with the key or sign-in that goes with each request. GitHub notices that come through CortexKit's server can be read, too. |
| Agent Foundational Toolkit | The web pages that your Fonsos read and what they download for it, for example language servers and the search model. If you set up an online service for the search in your code: the pieces of code that are sent there, each search question, and the key for that service. When a command uses one of your saved keys: its requests, with the key. |
| Credential Vault | The keys to your sign-ins. The vault renews them at each provider by itself, and in that connection the long-lived key of a sign-in can be read, and the new ones that come back. A new API key can be read once, when the vault checks it while you save it. Secrets for your Fonsos' programs aren't sent. |
| Browser and Computer Use | Every page that a Fonso opens in its own browser, and everything it types and sends there, sign-ins included, as with your own browser. |
| Voice and Media | Your voice messages and dictation, with the names sent along as spelling hints; the words of a call and the summary of your Fonso's recent work that goes to the voice; your requests for pictures, video and speech and what comes back; and the key you use there. The sound and camera of a call from your phone go straight from it to the provider. |
| Automations | The web pages that an automation asks for and the answers it gets, with the key it sends, if you've allowed it one. |
| Agent Coordination | Which skills you install from GitHub, and their content. If you set up an online service for the search in skills: the texts of your skills, each search question, and the key for that service. |
| Usage Limits | Your limits, balances and plan at each provider, your email address there, and the sign-in or key they're read with. Also a saved reset, when one is used. |
| Context and Memory Manager | Nothing with the settings of a new computer. If you set up an online service for search by meaning: the texts that are indexed, each search question, and the key for that service. |
| Connected Devices | The names and addresses of your devices, and this computer's sign-in to the account service. Never what two of your devices say to each other. |
| Backup and Restore | How large your backups are and when they're made, and this computer's sign-in to the backup service. Never what's in them. |
| CortexKit account | Your account's email address, the names of your computers, and the short-lived sign-in to your account. Never the key that proves this computer's identity. |
| Model Catalog | Only that this computer asks CortexKit for its public list of models and prices. |

What stays closed in every case is encrypted on your computer before it leaves, with keys that only your own devices have.

## If the certificate can't be found

If CortexKit says that the certificate can't be found on your computer's list, ask the administrator to add it there. It must be on the list of the system itself. A certificate that only your browser knows, or a variable such as `CURL_CA_BUNDLE`, isn't enough.

On Linux, the Fonsos' browser is Google Chrome, and Chrome has a list of its own there, in `~/.pki/nssdb`. For websites, the certificate has to be on that list, too.

You don't need to restart anything: a certificate that's added while CortexKit runs counts within about a minute. When a certificate is taken off the list, run `ck stack restart`, so that no part accepts it any longer.

## Networks with a proxy

Some company networks let programs reach the internet only through a proxy. `ck setup`, `ck upgrade` and `ck doctor` use the first one that they find:

1. The variables `HTTPS_PROXY`, `HTTP_PROXY` and `ALL_PROXY` of your terminal. `NO_PROXY` names the servers that go direct.
2. The proxy in CortexKit's settings.
3. On macOS and Windows, the proxy in the system's network settings.

Allow `cortexkit.io` for the release list and files. Allow `github.com` and `release-assets.githubusercontent.com` as a second way to get the files.

CortexKit's parts, such as the one that talks to your AI provider, don't start from your terminal. They don't know its variables, and some of them may not use the proxy in the system's network settings either. So save the proxy in CortexKit's settings.

### Save the proxy for CortexKit

On macOS and Windows, `ck setup` saves a fixed proxy from the system's network settings by itself, with its exceptions. It has to be the one for encrypted websites (HTTPS) and an HTTP proxy.

If the proxy isn't in those settings, set the variable and run `ck setup`. A variable of your terminal comes first. On macOS and Linux, type `export HTTPS_PROXY=http://proxy.example:8080` with your proxy's address. In PowerShell on Windows, type `$env:HTTPS_PROXY = "http://proxy.example:8080"`. Setup saves the proxy and says so. If CortexKit ran before, run `ck stack restart` afterwards, because each part uses the proxy from its next start.

You can also set it yourself in Alfonso, in the settings of the CortexKit service, or in the file `daemon.jsonc` in CortexKit's settings folder:

```json
{
  "proxy": {
    "address": "http://proxy.example:8080",
    "direct": ["intranet.example"]
  }
}
```

`direct` names the servers that CortexKit reaches without the proxy. `ck setup` never changes a proxy that is saved already.

All of CortexKit's traffic goes through this proxy. So with [Settings protection](../how-it-works/settings.md#settings-protection) on, CortexKit asks you before it uses another one or none. It doesn't ask if you chose the safety level Open. And while a proxy is saved, Settings protection doesn't go on by itself: turn it on with `ck config protect on`.

**On a Mac, with a proxy in the same network:** macOS asks once for each part of CortexKit that goes online whether it may find devices on local networks, for example 'Allow "AI Model Routing" to find devices on local networks?' Press Allow in each window. Otherwise that part stays without an internet connection. A proxy outside your own network causes no such windows.

### A proxy with a name and password

CortexKit doesn't save them, because settings files are no place for a password. In the terminal, they go into the variable: `HTTPS_PROXY=http://name:password@proxy.example:8080`. Write special characters in them with a percent sign, for example `%40` for `@`.

CortexKit's parts go online only if the CortexKit service gets the variable, too. On Linux, write it into a file that only you can read:

```sh
mkdir -p ~/.config/environment.d
touch ~/.config/environment.d/90-proxy.conf
chmod 600 ~/.config/environment.d/90-proxy.conf
```

Open the file and write this line into it, with your own values:

```
HTTPS_PROXY=http://name:password@proxy.example:8080
```

Then let Linux read it, and restart CortexKit:

```sh
systemctl --user daemon-reload
ck stack restart
```

Every program that Linux starts for you in this way gets the variable, not only CortexKit. Leave the proxy in CortexKit's settings empty, because it would count first.

macOS and Windows have no such file. Ask your administrator for a proxy that needs no sign-in for this computer.

### What works

Connections to this computer and to private addresses always go direct. HTTP and SOCKS5 proxies work; on Windows, the downloads of setup and updates need an HTTP proxy. When a proxy is set and doesn't answer, CortexKit doesn't go around it. It says which proxy that is and where it is set.

CortexKit doesn't use:

- **A script that chooses the proxy** (often called PAC) or automatic detection. Ask your administrator for the proxy's address and set `HTTPS_PROXY`.
- **A sign-in with your Windows account** (NTLM or Kerberos). Ask for a proxy that takes a name and password or needs no sign-in.

On macOS and Linux, set the variable in the terminal before the first command. The installer's own `curl` reads only the variables, so this also counts on macOS when the proxy is in the network settings already:

```sh
export HTTPS_PROXY=http://proxy.example:8080
curl -fsSL https://cortexkit.io/install | bash
```

`ck doctor` says when a proxy doesn't let CortexKit through, and when only your terminal knows the proxy.

## Exclude CortexKit from the inspection

Most antivirus programs can leave programs out of the inspection. The setting is often called "HTTPS scanning" or "encrypted connections scanning". Add CortexKit's programs there. They are in these folders:

- macOS: `~/.local/share/cortexkit/bin`, `~/.local/share/cortexkit/cmd` and `~/.local/share/cortexkit/apps`
- Linux: `~/.local/share/cortexkit/bin` and `~/.local/share/cortexkit/cmd`
- Windows: `%LOCALAPPDATA%\cortexkit\bin` and `%LOCALAPPDATA%\cortexkit\cmd`

Then run `ck doctor`. It shouldn't mention an inspection any longer.
