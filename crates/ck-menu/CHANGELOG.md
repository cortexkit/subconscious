# Changelog

## 0.1.15

- On Windows, the menu, its dots and its questions are sharp on a display with a scale above 100 %.

## 0.1.14

- On GNOME, the icon is white on the black top bar.

## 0.1.13

- On a Mac, "Open Alfonso" opens the installed app. macOS could open any other copy that it knew, for example an old one on an external disk.

## 0.1.12

- Each module in the Modules menu has a dot in front of its name: a full green one when it runs, a half yellow one when it starts, stops or has a problem, a red one with an exclamation mark when it doesn't work, and a grey ring when it is off or its state isn't known.
- The first line of the menu keeps the number of modules when something is wrong and adds how many have a problem. A module that you just started, restarted or stopped here no longer counts as one.
- The menu requires `subc-os` 0.1.101, the version already used by the workspace.

## 0.1.11

- The menu shows the CortexKit logo. On macOS, it matches the other menu bar icons even when it shows a blue update dot or an orange attention mark.

## 0.1.10

- The menu starts one `ck` instead of two each time it reads the state. With an older `ck`, it still starts both.

## 0.1.9

- No change in behaviour: a test of it is faster.

## 0.1.8

- No change in behaviour: its dependencies are newer.

## 0.1.7

- The menu uses less power. While it is closed and nothing runs, it wakes the computer once a second instead of ten times, and reads the state every two minutes instead of every thirty seconds. Clicks, opening the menu and quitting are as quick as before. The icon can show a change up to two minutes later.

## 0.1.6

- The name and icon that Windows shows for the program come from the shared library `cortexkit-windows-program-info`. Nothing changes for a person.

## 0.1.5

- The menu asks for the state with `ck stack status --quick`, which starts no programs of the modules.
- macOS: the menu appears in the menu bar. It ended right after its start, because it took macOS's answer "this is already so" for a failure.

## 0.1.4

- Windows calls the menu "CortexKit menu", with CortexKit's icon, in the notice that it runs when you log in and in Task Manager. It said "ck-menu".

## 0.1.3

- The menu works on a new computer: it finds `ck` in `cmd/`, where setup installs it. It looked only in `bin/`, so it could show no state, start or stop nothing and offer no update.

## 0.1.2

- On macOS, the Open at login entry identifies itself as part of CortexKit, so background-activity notices and Login Items show "CortexKit" instead of the signing certificate holder's personal name. An existing entry is left unchanged until the menu enables it again.

## 0.1.1

- Use subc-os 0.1.69.

## 0.1.0

- Add a CortexKit menu to start, stop, or restart the stack or one module, open Alfonso, and see and install updates. The menu starts at login by default; you can turn that off in the menu.
