@echo off
setlocal
cd /d "%~dp0"
echo Starting Liusheng local player at http://localhost:4783
start "liusheng-server" /min python -m http.server 4783 --bind 127.0.0.1
timeout /t 1 >nul
start "" msedge "http://localhost:4783"
endlocal
