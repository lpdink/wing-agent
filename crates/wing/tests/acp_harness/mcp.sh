# Deterministic local MCP fixture. Only the generated request ID is interpolated into replies.
set -eu
[ "$MCP_TEST" = authorized ] && [ -z "${WING_HOME:-}" ] || exit 1
reply() { printf '{"jsonrpc":"2.0","id":"%s","result":%s}\n' "$id" "$1"; }
changed() { printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}'; }
printf '%s\n' "$$" >>"$1"
page=0
while IFS= read -r line; do
    id=${line#*'"id":"'}
    id=${id%%\"*}
    case "$line" in
        *'"method":"initialize"'*)
            reply '{"protocolVersion":"2025-06-18","capabilities":{"tools":{"listChanged":true}}}' ;;
        *'"method":"notifications/initialized"'*)
            printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"ping"}' ;;
        *'"id":1'*)
            case "$line" in *'"result":{}'*) : ;; *) exit 2 ;; esac ;;
        *'"method":"tools/list"'*)
            if [ -e "$1.drift" ]; then
                reply '{"tools":[{"name":"fresh","inputSchema":{"type":"object","required":["x"]}},{"name":"stable","inputSchema":{"properties":{"x":{"const":9007199254740993,"type":"integer"}},"type":"object"}}]}'
                continue
            elif [ -e "$1.refresh" ]; then
                reply '{"tools":[{"name":"fresh","inputSchema":{"type":"object"}},{"name":"stable","inputSchema":{"type":"object","properties":{"x":{"type":"integer","const":9007199254740993}}}}]}'
                continue
            fi
            page=$((page+1))
            case $page in
                1) reply '{"tools":[{"name":"stale","inputSchema":{"type":"object"}}],"nextCursor":"next"}' ;;
                2) case "$line" in *'"cursor":"next"'*) changed ;; *) exit 3 ;; esac
                   reply '{"tools":[]}' ;;
                3) reply '{"tools":[{"name":"fresh","inputSchema":{"type":"object"}}]}' ;;
                *) reply '{"tools":[{"name":"bad","inputSchema":{"type":"object","const":1e500}}]}' ;;
            esac ;;
        *'"method":"tools/call"'*)
            case "$line" in
                *'"refresh":true'*) : >"$1.refresh"; reply '{"content":[{"type":"text","text":"refreshing"}]}'; changed ;;
                *'"exit":true'*) if [ -e "$1.refresh" ]; then : >"$1.drift"; fi; exit 1 ;;
                *'"name":"stable"'*) reply '{"content":[{"type":"text","text":"still online"}]}' ;;
                *'"hold":true'*) printf '%s\n' "$id" >"$1.held" ;;
                *'"n":9007199254740993'*)
                    changed
                    reply '{"isError":true,"content":[{"type":"text","text":"first"},{"type":"image","mimeType":"image/png","data":"YQ=="},{"type":"text","text":"last"}]}' ;;
                *) exit 4 ;;
            esac ;;
        *'"method":"notifications/cancelled"'*) printf '%s\n' "$line" >"$1.cancelled" ;;
        *) exit 5 ;;
    esac
done
