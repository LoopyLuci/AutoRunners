# CLI and REST/OpenAPI/SSE smoke test against the running AutoRunners service. Read-only except refused destructive calls.
$ErrorActionPreference = 'Continue'
$ar = "$env:LOCALAPPDATA\Programs\AutoRunners\autorunners.exe"
$base = 'http://127.0.0.1:47800'
$tok = (Get-Content "$env:LOCALAPPDATA\AutoRunners\api-token" -Raw).Trim()
$H = @{ Authorization = "Bearer $tok" }
$script:pass = 0; $script:total = 0
function Check($name, $ok, $detail) { $script:total++; if ($ok) { $script:pass++ }; "[{0}] {1} :: {2}" -f ($(if ($ok) {'PASS'} else {'FAIL'})), $name, $detail }

$help = & $ar --help 2>&1 | Out-String
Check 'cli: --help lists ops' ($help -match 'health-check' -and $help -match 'simulate-resume') "$(($help -split "`n").Count) lines"
$st = & $ar status --json 2>&1 | Out-String | ConvertFrom-Json
Check 'cli: status --json' ($st.slots.Count -eq 5) "$($st.slots.Count) slots: $(($st.slots | % { "$($_.name)=$($_.state)" }) -join ', ')"
$o = & $ar stop 2>&1 | Out-String; $rc = $LASTEXITCODE
Check 'cli: destructive stop without --yes refused' ($rc -ne 0 -and $o -match 'confirm|--yes') "rc=$rc $($o.Trim())"
$o = & $ar no-such-op 2>&1 | Out-String; Check 'cli: unknown op -> error' ($LASTEXITCODE -ne 0) $o.Trim()

$p = Invoke-RestMethod "$base/api/v1/ping"
Check 'rest: ping (no auth)' ($p.ok -eq $true) "$($p.service) $($p.version)"
try { Invoke-RestMethod "$base/api/v1/status" | Out-Null; Check 'rest: no token -> 401' $false 'got 200' } catch { Check 'rest: no token -> 401' ($_.Exception.Response.StatusCode.value__ -eq 401) "HTTP $($_.Exception.Response.StatusCode.value__)" }
$s = Invoke-RestMethod "$base/api/v1/status" -Headers $H
Check 'rest: GET /api/v1/status' ($s.ok -and $s.result.slots.Count -eq 5) "supervisor=$($s.result.supervisor)"
$t = Invoke-RestMethod "$base/api/v1/telemetry" -Headers $H
Check 'rest: GET /api/v1/telemetry' ($t.ok) (($t.result | ConvertTo-Json -Depth 2 -Compress).Substring(0,160))
$api = Invoke-RestMethod "$base/openapi.json"
Check 'rest: openapi.json' ($api.openapi -eq '3.1.0') "$(@($api.paths.PSObject.Properties).Count) paths"
$e = Invoke-RestMethod "$base/api/v1/events?kind=power&limit=3" -Headers $H
Check 'rest: GET events?kind=power' ($e.ok -and @($e.result).Count -ge 1) "$(@($e.result).Count) events; last: $(@($e.result)[-1].message)"
$r = Invoke-RestMethod "$base/api/v1/ops" -Method Post -Headers $H -ContentType 'application/json' -Body '{"op":"jobs","params":{"limit":3}}'
Check 'rest: POST /api/v1/ops {op:jobs}' ($r.ok -and @($r.result).Count -ge 1) "$(@($r.result).Count) jobs; last: $(@($r.result)[-1].name) $(@($r.result)[-1].result)"
try { $r = Invoke-RestMethod "$base/api/v1/stop" -Method Post -Headers $H -ContentType 'application/json' -Body '{}'; Check 'rest: destructive stop without confirm refused' (-not $r.ok) $r.error } catch { Check 'rest: destructive stop without confirm refused' $true "HTTP $($_.Exception.Response.StatusCode.value__) $($_.ErrorDetails.Message)" }
$sse = & curl.exe -s -N --max-time 9 -H "Authorization: Bearer $tok" "$base/api/v1/stream" 2>&1 | Out-String
$n = ([regex]::Matches($sse, '(?m)^event: telemetry')).Count
Check 'rest: SSE /api/v1/stream' ($n -ge 3) "$n telemetry events in 9 s"
"== CLI + REST: $script:pass/$script:total passed"
if ($script:pass -ne $script:total) { exit 1 }
