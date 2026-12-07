# Runs every interface smoke test. Needs C:\ar\pytest-venv (a2a-sdk, acp-sdk, mcp) and C:\ar\acpclient-venv (agent-client-protocol).
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
Push-Location $here
"### CLI + REST";                pwsh -NoProfile -File .\test_cli_rest.ps1
"### MCP (stdio + HTTP)";         C:\ar\pytest-venv\Scripts\python.exe .\test_mcp.py
"### A2A";                        C:\ar\pytest-venv\Scripts\python.exe .\test_a2a.py
"### Agent Communication Protocol"; C:\ar\pytest-venv\Scripts\python.exe .\test_acp_comm.py
"### Agent Client Protocol";      C:\ar\acpclient-venv\Scripts\python.exe .\test_acp_client.py
Pop-Location
