> 来源 `T/C/verify/phase5/five-version-recomputed.tsv`，原件第 1–53 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# five-version-recomputed.tsv

| version | protocol | case | actual_host_calls | success | provider_requests | first_result | artifacts |
| --- | --- | --- | --- | --- | --- | --- | --- |
| r0 | openai | plain | 1 | True | 2 | host-result-verified | T/C/agent/phase5/runs/remote-r0-openai-plain.PU56uHWn/case |
| r0 | openai | wide | 0 | False | 2 | Error: tool call 'CaptureTool' was NOT executed — the arguments you generated are invalid.\nTool call contains an integer outside the supported 64-bit range\nPlease re-issue the tool call with corrected arguments. | T/C/agent/phase5/runs/remote-r0-openai-wide.ssfxwuN2/case |
| r0 | openai | mixed | 0 | False | 2 | Error: tool call 'CaptureTool' was NOT executed — the arguments you generated are invalid.\nupstream JSON exceeds the provider structure limit\nPlease re-issue the tool call with corrected arguments. | T/C/agent/phase5/runs/remote-r0-openai-mixed.qRbrUZme/case |
| r0 | anthropic | plain | 1 | True | 2 | host-result-verified | T/C/agent/phase5/runs/remote-r0-anthropic-plain.qyVPnb3m/case |
| r0 | anthropic | wide | 0 | False | 2 | Error: tool call 'CaptureTool' was NOT executed — the arguments you generated are invalid.\nTool call contains an integer outside the supported 64-bit range\nPlease re-issue the tool call with corrected arguments. | T/C/agent/phase5/runs/remote-r0-anthropic-wide.2RkL1WGI/case |
| r0 | anthropic | mixed | 0 | False | 2 | Error: tool call 'CaptureTool' was NOT executed — the arguments you generated are invalid.\nupstream JSON exceeds the provider structure limit\nPlease re-issue the tool call with corrected arguments. | T/C/agent/phase5/runs/remote-r0-anthropic-mixed.AHZQfxpD/case |
| phase4 | openai | plain | 1 | True | 2 | host-result-verified | T/C/agent/phase5/runs/remote-phase4-openai-plain.zbrBXPh1/case |
| phase4 | openai | wide | 0 | False | 2 | remote tool 'CaptureTool' failed to dispatch: the remote writer cannot encode lossless tool arguments | T/C/agent/phase5/runs/remote-phase4-openai-wide.MJ42Cs6k/case |
| phase4 | openai | mixed | 0 | False | 2 | remote tool 'CaptureTool' failed to dispatch: the remote writer cannot encode lossless tool arguments | T/C/agent/phase5/runs/remote-phase4-openai-mixed.SjMruskV/case |
| phase4 | anthropic | plain | 1 | True | 2 | host-result-verified | T/C/agent/phase5/runs/remote-phase4-anthropic-plain.YyZRFjr0/case |
| phase4 | anthropic | wide | 0 | False | 2 | remote tool 'CaptureTool' failed to dispatch: the remote writer cannot encode lossless tool arguments | T/C/agent/phase5/runs/remote-phase4-anthropic-wide.V8N0T4Me/case |
| phase4 | anthropic | mixed | 0 | False | 2 | remote tool 'CaptureTool' failed to dispatch: the remote writer cannot encode lossless tool arguments | T/C/agent/phase5/runs/remote-phase4-anthropic-mixed.1z0WVZd5/case |
| base | openai | plain | 1 | True | 2 | host-result-verified | T/C/agent/phase5/runs/remote-base-openai-plain.6TMFE4uj/case |
| base | openai | wide | 0 | False | 2 | remote tool 'CaptureTool' failed to dispatch: the remote writer cannot encode lossless tool arguments | T/C/agent/phase5/runs/remote-base-openai-wide.X3eKh2lR/case |
| base | openai | mixed | 0 | False | 2 | remote tool 'CaptureTool' failed to dispatch: the remote writer cannot encode lossless tool arguments | T/C/agent/phase5/runs/remote-base-openai-mixed.fzhwPh6E/case |
| base | anthropic | plain | 1 | True | 2 | host-result-verified | T/C/agent/phase5/runs/remote-base-anthropic-plain.0yvEQUBu/case |
| base | anthropic | wide | 0 | False | 2 | remote tool 'CaptureTool' failed to dispatch: the remote writer cannot encode lossless tool arguments | T/C/agent/phase5/runs/remote-base-anthropic-wide.lliHkp40/case |
| base | anthropic | mixed | 0 | False | 2 | remote tool 'CaptureTool' failed to dispatch: the remote writer cannot encode lossless tool arguments | T/C/agent/phase5/runs/remote-base-anthropic-mixed.XocWxFnq/case |
| py | openai | plain | 1 | True | 2 | host-result-verified | T/C/agent/phase5/runs/remote-py-openai-plain.UTziHSLK/case |
| py | openai | wide | 1 | True | 2 | host-result-verified | T/C/agent/phase5/runs/remote-py-openai-wide.kwm6ayJy/case |
| py | openai | mixed | 1 | True | 2 | host-result-verified | T/C/agent/phase5/runs/remote-py-openai-mixed.TLWUGsEJ/case |
| py | openai | cancel | 1 | False | 1 | Tool call interrupted by user. | T/C/agent/phase5/runs/remote-py-openai-cancel.8vtPO7P8/case |
| py | openai | disconnect | 1 | False | 2 | remote tool call aborted: connection closed | T/C/agent/phase5/runs/remote-py-openai-disconnect.8vQJ6Z95/case |
| py | openai | timeout | 1 | False | 2 | remote tool 'CaptureTool' timed out after 1s | T/C/agent/phase5/runs/remote-py-openai-timeout.RKMQYGE2/case |
| py | openai | forbidden | 0 | False | 2 | Error: unknown tool: CaptureTool, or you don't have permission to use it. | T/C/agent/phase5/runs/remote-py-openai-forbidden.vZOBzdMI/case |
| py | openai | bash-deny | 0 | False | 2 | ❌ Command rejected by user. | T/C/agent/phase5/runs/remote-py-openai-bash-deny.iapBrJY0/case |
| py | openai | nonfinite | 1 | True | 2 | host-result-verified | T/C/agent/phase5/runs/remote-py-openai-nonfinite.18WXCZ4W/case |
| py | anthropic | plain | 1 | True | 2 | host-result-verified | T/C/agent/phase5/runs/remote-py-anthropic-plain.NSMC0g2u/case |
| py | anthropic | wide | 1 | True | 2 | host-result-verified | T/C/agent/phase5/runs/remote-py-anthropic-wide.h4fYP4R4/case |
| py | anthropic | mixed | 1 | True | 2 | host-result-verified | T/C/agent/phase5/runs/remote-py-anthropic-mixed.gRnJ1t34/case |
| py | anthropic | cancel | 1 | False | 1 | Tool call interrupted by user. | T/C/agent/phase5/runs/remote-py-anthropic-cancel.JcQh6art/case |
| py | anthropic | disconnect | 1 | False | 2 | remote tool call aborted: connection closed | T/C/agent/phase5/runs/remote-py-anthropic-disconnect.Tbzmsnth/case |
| py | anthropic | timeout | 1 | False | 2 | remote tool 'CaptureTool' timed out after 1s | T/C/agent/phase5/runs/remote-py-anthropic-timeout.2Om8aq3R/case |
| py | anthropic | forbidden | 0 | False | 2 | Error: unknown tool: CaptureTool, or you don't have permission to use it. | T/C/agent/phase5/runs/remote-py-anthropic-forbidden.uR1xRdlU/case |
| py | anthropic | bash-deny | 0 | False | 2 | ❌ Command rejected by user. | T/C/agent/phase5/runs/remote-py-anthropic-bash-deny.uoi9C10V/case |
| final | openai | plain | 1 | True | 2 | host-result-verified | T/C/agent/phase5/runs/remote-final-openai-plain.ST328nCZ/case |
| final | openai | wide | 1 | True | 2 | host-result-verified | T/C/agent/phase5/runs/remote-final-openai-wide.B61ScQOT/case |
| final | openai | mixed | 1 | True | 2 | host-result-verified | T/C/agent/phase5/runs/remote-final-openai-mixed.4mgFEDXJ/case |
| final | openai | cancel | 1 | False | 1 | Tool call interrupted by user. | T/C/agent/phase5/runs/remote-final-openai-cancel.8pU08v3p/case |
| final | openai | disconnect | 1 | False | 2 | remote tool call aborted: connection closed | T/C/agent/phase5/runs/remote-final-openai-disconnect.p6kWPXnR/case |
| final | openai | timeout | 1 | False | 2 | remote tool 'CaptureTool' timed out after 1s | T/C/agent/phase5/runs/remote-final-openai-timeout.0Y4DeEMe/case |
| final | openai | forbidden | 0 | False | 2 | Error: unknown tool: CaptureTool, or you don't have permission to use it. | T/C/agent/phase5/runs/remote-final-openai-forbidden.jIDsBLRK/case |
| final | openai | bash-deny | 0 | False | 2 | ❌ Command rejected by user. | T/C/agent/phase5/runs/remote-final-openai-bash-deny.ACU7AVa2/case |
| final | openai | nonfinite | 1 | True | 2 | host-result-verified | T/C/agent/phase5/runs/remote-final-openai-nonfinite.9ouoxjxP/case |
| final | anthropic | plain | 1 | True | 2 | host-result-verified | T/C/agent/phase5/runs/remote-final-anthropic-plain.VgDanTyX/case |
| final | anthropic | wide | 1 | True | 2 | host-result-verified | T/C/agent/phase5/runs/remote-final-anthropic-wide.D6qKPYcH/case |
| final | anthropic | mixed | 1 | True | 2 | host-result-verified | T/C/agent/phase5/runs/remote-final-anthropic-mixed.BIoUrq8P/case |
| final | anthropic | cancel | 1 | False | 1 | Tool call interrupted by user. | T/C/agent/phase5/runs/remote-final-anthropic-cancel.NBBBrYSx/case |
| final | anthropic | disconnect | 1 | False | 2 | remote tool call aborted: connection closed | T/C/agent/phase5/runs/remote-final-anthropic-disconnect.l4BAIkNB/case |
| final | anthropic | timeout | 1 | False | 2 | remote tool 'CaptureTool' timed out after 1s | T/C/agent/phase5/runs/remote-final-anthropic-timeout.3wPZzVWi/case |
| final | anthropic | forbidden | 0 | False | 2 | Error: unknown tool: CaptureTool, or you don't have permission to use it. | T/C/agent/phase5/runs/remote-final-anthropic-forbidden.CW0pRER6/case |
| final | anthropic | bash-deny | 0 | False | 2 | ❌ Command rejected by user. | T/C/agent/phase5/runs/remote-final-anthropic-bash-deny.nK6GmkPc/case |
