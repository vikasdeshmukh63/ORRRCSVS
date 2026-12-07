@echo off
REM Windows entry: agent\scripts\dev-run.cmd [--release] [-- folder-args...]
setlocal
cd /d "%~dp0..\.."
bash "%~dp0dev-run" %*
