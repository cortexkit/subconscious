---
title: Use Alfonso on your computer
description: Opening Alfonso, making your first Fonso, approvals, your account, spending limits, updates, and what is kept where.
---

Alfonso is the CortexKit app for macOS, Windows and Linux. In it you talk to your Fonsos. A Fonso is an AI partner that you work with over weeks and months: it remembers what you did together and keeps a board of its work.

Alfonso doesn't run the Fonsos. CortexKit does, in the background, so they go on working when Alfonso is closed.

## Open Alfonso

Alfonso comes with CortexKit. The app Alfonso Setup always installs it, and [first-time setup](./first-setup.md) in the terminal asks whether you want it.

- **macOS:** open Alfonso from the Applications folder. If you installed it with CortexKit 0.25.72 or older, it is in the Applications folder of your home folder until the next update.
- **Windows:** open Alfonso from the Start menu.
- **Linux:** open Alfonso from your applications menu.

## The first page

While you have no Fonso yet, Alfonso opens on **Welcome to Alfonso**. It has two steps: **Connect an AI plan** and **Make your first Fonso**. Below them are three things that can wait: a phone, backup, and a CortexKit account.

## Connect an AI plan or a key

A Fonso thinks with an AI model from a provider that you choose. Pick ChatGPT, Claude or Google to sign in with a plan you already have. You can also pick another provider or use an API key. With a key, the provider charges you for each use.

To add more later, open **Sign-ins & keys** and press **Add a sign-in or a key…**. The Credential Vault on your computer keeps them.

## Make your first Fonso

The first page offers two kinds:

- **Personal assistant** helps with everyday work and needs no folder.
- **Project partner** works on code in a folder that you choose.

To make another one later, open the command list with ⌘K on macOS or Ctrl+K on Windows and Linux, and pick **New Fonso…**. Choose a workspace and a project. Then say what the Fonso is in charge of, and choose its name, its model and its persona, which sets its instructions and tools. **Hire** makes it.

## Talk to a Fonso

Pick a Fonso in the rail on the left. Its chat stands in the middle of the **Focus** view. Type in the message box and press Return, or Enter on Windows and Linux. You can also write while the Fonso is replying:

| macOS | Windows and Linux | What it does |
| --- | --- | --- |
| Return | Enter | adds your message to the reply that is running |
| ⌘Return | Ctrl+Enter | sends it when the reply ends |
| Hold ⌥Return | Hold Alt+Enter | stops the reply, then sends it |

Change these keys in **Settings**, under **Appearance & input**.

**How much you see.** **Chat detail** at the top of the chat has four levels. **Conversation** shows messages only. **Activity** adds one line for each stretch of work. **Work** opens the newest stretch. **Everything** shows every step.

**Files and pictures.** Press **Attach files**, drop files on the message box, or paste a picture. The Fonso's model decides which kinds it takes.

**Voice.** On macOS and Windows, the microphone records a voice message of up to ten minutes. The key is ⇧⌘M or Ctrl+Shift+M. Press **Done**, and the recording becomes text in the message box. It's never sent by itself. The microphone shows only where something can turn speech into text. On Linux, Alfonso doesn't record yet.

**Questions.** When a Fonso needs a decision, it asks. The question shows in the chat and under **Asks**. Pick an answer, write your own, ask for clarification, or park the question for later.

**The board.** **Board** shows the work the Fonso has taken on and what each piece waits for.

**Delegated work.** A Fonso can hand parts of its work to helpers. **Delegated work** lists them and shows how each one ran. To stop everything a Fonso started, right-click it in the rail. The command is the last one in the menu.

**Model and harness.** To change the model, click its name in the chat. The harness is the program that runs the Fonso. It stands in the Fonso's details: right-click the Fonso in the rail and choose **Details…**.

**Archive.** To put a Fonso away, choose **Archive…** in its details. It stops and is saved to one file. To get it back, open the **Fleet** view, pick it under **Archived** and press **Bring back…**.

## Approve something, and take it back

A Fonso asks before it does something that needs your permission. The request arrives as a card in **Approvals**. Open it with ⇧⌘P or Ctrl+Shift+P.

The card says who asks, what they want to do and which computer it affects. Then you choose:

- **Allow once** or **Run once** covers this one request.
- A choice that starts with **Always allow** is a standing permission. The card says exactly what it covers, for example certain programs in one project. It holds until you take it back.
- **Decline** or **Don't run** refuses it.

Some choices ask you to verify it's you, with your fingerprint, your face, Windows Hello or your password. No answer never counts as a yes.

To take a permission back, open **Computers**. **Permissions** lists every standing permission on this computer and who holds it. Pick one and press **Revoke**.

How often CortexKit asks depends on its **Safety level**: Open, Balanced, Careful or Locked. Choose it in **Settings**.

## Sign in to an account, add this computer, add a phone

You need an account only for cloud backup and to reach your Fonsos from a phone or another computer. It takes two steps:

1. Open **Computers** and press **Sign in or create an account**. Follow the steps to sign in. This puts the Alfonso app into your account.
2. Press **Add this computer…** and confirm once more in the browser. This adds the computer itself.

Only after the second step can your phone or another computer reach the Fonsos here.

The phone app shows the same Fonsos. To pair a phone, see [CortexKit on your phone](./phone.md).

## Work across your computers

Sign in to the same account on each computer and add each one as above. A new computer waits until you approve it on one that is in your account already: type the 12-digit code it shows under **Computers → Device approvals**. Then pair them in **Computers**. [Connect a second computer](./second-computer.md) explains each step. Both screens show a six-digit code. Press **They match** only if the codes are the same.

- **See its Fonsos here.** Press **Pair this app** in the other computer's row. Its Fonsos then show in this Alfonso, beside the ones on this computer.
- **Choose what is shared.** Each paired computer's row lists what the two may do on each other. Turn it on or off there.
- **Move a Fonso.** In its details, under **Computer**, choose **Move to another computer…**. Its chats, memory, notes and settings move with it.

To end a pairing, press **Unpair** in the computer's row.

## Set spending limits

A plan has a fixed price, so its use counts as $0 here. **Usage** shows how much of it is left. A key costs money for each use, and you can limit that.

Open **Analytics**, then **Budgets**. You can set a limit per day and per month, for everything together, for each Fonso, for a project or for one key. There is no limit until you set one.

You also choose what happens at a limit. **Refuse** stops new paid work. A running job pauses, and goes on when you raise the limit or when the day or month ends. **Ask me first** shows you a card that says what the job would spend.

In Model Runner, your limits stay in force while the Spending Tracker restarts or is stopped. A running turn pauses before its next paid step and goes on by itself when the Spending Tracker is back. A new message that costs money waits up to a minute, and then ends with the reason. Chats on a plan's own quota go on. If you switch the Spending Tracker off, your limits no longer apply.

Raising a limit asks you to verify it's you. Pictures, video and other media have rules of their own there. Without a rule, a Fonso asks each time.

## Update

**Settings** has an **Updates** page. It lists new versions for this computer and of the packages you installed.

- **To update CortexKit and its modules,** press **Update this computer…** on that page, or run `ck upgrade` in a terminal. On macOS and Linux, running chats usually go on during the update. If CortexKit has to restart, as it always does on Windows, your Fonsos pause until it's back.
- **To finish an update of Alfonso,** press **Restart Alfonso…** on that page, or quit Alfonso and open it again. Your Fonsos keep working meanwhile.

## If CortexKit doesn't answer

- **"CortexKit isn't running" or "CortexKit is stopped":** press **Start CortexKit**.
- **"CortexKit didn't start":** press **Try again**. If that doesn't help, press **Open the doctor**.
- **Alfonso can't connect:** it tries again every few seconds. After the computer starts, this can take a minute. **Try now** tries at once.
- **"Open Alfonso from its launcher":** on Windows and Linux, you opened another copy than the installed one. Press **Open Alfonso again**.
- **"Alfonso couldn't check this build":** press **Check again**.

**The doctor** finds out what is wrong, also when CortexKit doesn't run. Open the command list and pick **Call the doctor**. It lists what it found and offers **Fix it** where it can. You can also talk with it, once you give it an AI provider. It then sends its findings and the last lines of CortexKit's logs to that provider, but nothing before you start the talk.

See also [Troubleshooting](../troubleshooting/index.md).

**Report a problem** on [GitHub](https://github.com/cortexkit/subconscious/issues). Issues are public, so look through a log before you attach it. `ck doctor --issue` prepares a report with private details taken out, and asks before it sends anything: see [Send a report](../troubleshooting/send-a-report.md). For a security problem, don't open an issue. [Report it privately](https://github.com/cortexkit/subconscious/security/advisories/new).

## Find your way around

The rail lists your Fonsos, first the ones that need you, and below them the places. The tabs at the top are views, made of panes. **Focus** shows one Fonso, **Chats** several chats side by side, and **Fleet** a card for every Fonso. Right-click a pane to split it, close it or show something else in it. **Settings** has three appearances: Light, Warm and Dark.

| macOS | Windows and Linux | What it does |
| --- | --- | --- |
| ⌘K | Ctrl+K | command list |
| ⌥⌘↑ and ⌥⌘↓ | Ctrl+Alt+↑ and Ctrl+Alt+↓ | previous and next Fonso |
| Tab | Tab | next pane |
| ⌘N | Ctrl+N | new window |

The bar at the bottom shows the keys of the pane you're in.

These are the places:

- **Rooms:** channels and meetings that you and your Fonsos share.
- **Artifacts:** documents, pages and pictures that your Fonsos made for you.
- **Automations:** what your Fonsos do on a schedule or when something happens. In Alfonso 0.2.2 and older this page is called **Flows**.
- **Catalog:** plugins, skills, personas and other packages to install.
- **Computers:** your account, computers and permissions.
- **Backup & Restore:** your cloud backups, and restoring from them. Until you turn on cloud backup, nothing is backed up. Your chats are then kept on this computer alone.
- **Sign-ins & keys:** the plans, keys and passwords your Fonsos can use.
- **Projects & Workspaces:** the folders your Fonsos work in, and how they are grouped.
- **Memories:** what your Fonsos remember about you and your projects.
- **Usage:** how much of each plan is left.
- **Analytics:** what the work cost, by day, model, Fonso and project.
- **Settings:** for this app and for CortexKit's modules.
- **CortexKit on this computer:** whether each module works. To open it, press the words about modules at the bottom right of the window.

## What is kept where

CortexKit keeps your Fonsos, their chats and your keys on your computer. Alfonso itself keeps its settings, its window layout, unsent messages and a log:

| System | Settings | Log |
| --- | --- | --- |
| macOS | `~/Library/Application Support/Alfonso` | `~/Library/Logs/Alfonso` |
| Windows | `%APPDATA%\Alfonso` | `%LOCALAPPDATA%\Alfonso\Logs` |
| Linux | `~/.config/Alfonso` | `~/.local/state/Alfonso/logs` |

To remove CortexKit and Alfonso, see the end of the page for your system: [macOS](./install-macos.md#uninstall), [Windows](./install-windows.md#uninstall) or [Linux](./install-linux.md#uninstall).

## What leaves your computer

- **To the AI provider you chose:** your messages, and what the Fonso reads to answer them. Your voice recordings, if a provider turns them into text.
- **To services you connect:** what a Fonso does there, such as in your mailbox.
- **To the CortexKit account service:** your sign-in and the list of your devices, if you use an account.
- **Through the CortexKit relay:** the traffic between your devices when they can't reach each other directly. It's encrypted, and the relay can't read it.
- **To CortexKit's cloud storage:** your backups, if you turn on cloud backup. They are encrypted on your computer first, and CortexKit can't read them.
- **To your other computer:** a Fonso that you move there. It is encrypted for that computer on its way.
- **To `cortexkit.io`:** a request for the list of new versions and for the list of CortexKit's signing keys, every ten minutes while CortexKit runs. Updates download from `cortexkit.io`, with GitHub as a second way to get the files.
- **To the CortexKit catalog:** a request for its public list of packages. It carries no account or key.
- **To websites whose secrets you keep in Sign-ins & keys:** a request for the site's icon, which the list shows.

Alfonso sends no usage statistics.
