# Bring back a backup on a new computer

Your old computer is lost or broken, and it had a cloud backup. On the new one,
install CortexKit and sign in to the same account. Then bring the backup back in
a terminal:

1. `ck restore --list` shows the computers that have a backup, with the date and
   the backup's ID. Two computers can have the same name, so look at the date.
2. `ck restore --plan --backup <id>` shows what comes back, what stays as it is,
   and what would be deleted on this computer. Nothing changes yet.
3. `ck restore --backup <id>` shows the plan again and asks you once, on this
   computer or on one of your devices, to confirm it.

Each part of CortexKit has to know how to bring its own data back. That comes
with new versions of the parts, one after the other. The plan names the parts
that can't do it yet and leaves them out.

If the old computer is still in your account, the plan says so. Remove it under
**Computers** first, then start the restore.

## What is deleted here

If you have already worked on the new computer, some of that can't stay beside
the backup. The plan lists it. A Fonso (an assistant that you set up) is always
shown by its name. Read that list before you confirm.

What the backup replaces is kept for 30 days.

## While it runs

The download can take hours, and until everything is back you can't chat on this
computer. You can close the terminal: the restore goes on, also after a restart.

- `ck restore --stop <run>` stops after the part that it is working on. If nothing
  was brought back yet, everything starts again as it was.
- `ck restore --continue <run>` goes on with the same backup, also after a power
  cut.

## Take it back

`ck restore --undo <run>` puts back what was on this computer before. What you
did with the restored data since then is taken back, too, and kept for 30 days.
CortexKit asks you to confirm. You can do this for 30 days, until you start
another restore or put this one away.

Two things stay: saved keys that came back into the Credential Vault, and a
computer that you removed from your account.

`ck restore --dismiss <run>` puts a finished restore and its open tasks away. You
can't take it back after that.
