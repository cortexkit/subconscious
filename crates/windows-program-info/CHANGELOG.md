# Changelog

## 0.1.0

- Windows shows a program by the name, publisher and icon inside its file: in the notice that a program starts at login, in Task Manager, and in firewall and "Do you want to allow this app" questions. A build script calls `embed` to put them there. It writes the object file for the linker itself, so neither the Windows SDK's `rc.exe` nor `windres` is needed, and it does nothing for other systems.
