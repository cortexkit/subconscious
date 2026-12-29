# Changelog

## 0.1.12

- After a power cut, your message hub still has everything that it confirmed to your other computers. It could lose what it had confirmed in the last two minutes: a permission you had just taken back could go on counting on another computer, and GitHub could stay without a computer that watches it, for good.
- On every computer, a power cut now costs at most the last second of messages between CortexKit's parts instead of the last two minutes.

## 0.1.11

- The message server takes the name of a reader only from the request's subject, which is what permissions see. A computer that is linked to your message hub could give another computer's reader as the name in the request's body, and so end or pause it.

## 0.1.10

- When this computer wakes from sleep, its link to the message hub is made anew within a few seconds. The old one could look alive for up to six minutes, and until then no message went to your other computers or came from them.

## 0.1.9

- After a power cut, the message server comes back on a slow computer too. It reads all its stored messages again then, and used to give up after ten seconds and start over, so with many messages it never came up. Now it goes on as long as it reads.
- When this computer is online again, messages from your other computers arrive within a few seconds. Now and then it took half a minute or more.

## 0.1.8

- The message server writes far less to the disk while messages flow. It saves how far each reader has read once a second instead of ten times. After a crash, a reader can get the messages of the last second a second time, where it was a tenth of a second; none is lost. A normal stop still saves everything.
- An idle computer is woken less often: the message server looks at its own state once a second, not ten times. A lost or a new link to the hub shows up to a second later in `ck health`, where it was a tenth of a second.

## 0.1.7

- Windows shows this program as "Message Bus Engine", with CortexKit's icon, in Task Manager and in firewall questions. It showed the file name. On the other systems nothing changes.

## 0.1.6

- The message hub starts on a nearly full disk. The server allowed its streams together no more than three quarters of the space that was free when it started, although they hardly ever fill what they reserve. On a computer with a few gigabytes left, the hub's streams were refused, and setup ended with "the message hub did not finish starting".

## 0.1.5

- The message server no longer opens its status page (`http` in `server.conf`). NATS serves that page without a password, so another person with an account on the same computer could read there how much runs and what the subjects and streams are called. No message was ever shown. `ck health` works as before.

## 0.1.4

- The hub's port for other computers (7422) listens at `127.0.0.1` only. Before, it listened on every network the computer was in, although your computers have reached the hub through Connected Devices for a while. Computers with CortexKit 0.24.99 or newer aren't affected; an older one has to be updated before it reaches a hub again.

## 0.1.3

- Start leaf connections with TLS, before sending any NATS metadata. The hub
  rejects plaintext connections, and relays can wait for the leaf to speak first.
- Hub and leaf engines must both support TLS-first; older engines cannot connect.

## 0.1.2

- Start hub instances only after the listener state arrives, with TLS 1.3 and an
  Ed25519 signer over the private channel. Refuse listener changes until restart
  and include listener binding in engine status.
- Leave hub configuration unread while idle, and report missing or invalid
  configuration as a refused state so hub setup can finish without restarting.

## 0.1.1

- Add a side-effect-free `--version` command.

## 0.1.0

- Embed the pinned NATS server with channel-backed leaf signing and remote reload.
