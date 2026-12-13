import json
import sys


def send(message):
    print(json.dumps({"jsonrpc": "2.0", **message}), flush=True)


def result(request_id, value):
    send({"id": request_id, "result": value})


def entry(name, description):
    return {
        "name": name,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": {"value": {"type": "string"}},
            "required": ["value"],
            "additionalProperties": False,
        },
    }


mode = sys.argv[1]
initialized = False
slow_request = None
cancel_seen = False
for line in sys.stdin:
    message = json.loads(line)
    request_id = message.get("id")
    method = message.get("method")
    if method == "initialize":
        assert message["params"]["protocolVersion"] == "2025-11-25"
        result(request_id, {
            "protocolVersion": "2099-01-01" if mode == "version" else "2025-06-18",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "fixture", "version": "1"},
        })
    elif method == "notifications/initialized":
        initialized = True
    elif method == "tools/list":
        assert initialized
        if "cursor" not in message["params"]:
            send({"id": "check-client-ping", "method": "ping"})
            ping = json.loads(sys.stdin.readline())
            assert ping == {"jsonrpc": "2.0", "id": "check-client-ping", "result": {}}
            result(request_id, {
                "tools": [entry("hidden", "Tool deliberately excluded by the host")],
                "nextCursor": "second",
            })
        elif mode == "cursor":
            result(request_id, {"tools": [], "nextCursor": "second"})
        else:
            result(request_id, {"tools": [
                entry("echo", "Return the argument from the fixture"),
                entry("save", "A mock mutable operation"),
                entry("slow", "Wait until the request is cancelled"),
                entry("failure", "Return a model-recoverable tool error"),
                entry("big", "Return a frame beyond the test client limit"),
            ]})
    elif method == "tools/call":
        name = message["params"]["name"]
        argument = message["params"]["arguments"]["value"]
        if name == "slow":
            slow_request = request_id
            continue
        if name == "big":
            result(request_id, {"content": [{"type": "text", "text": "x" * 1048576}]})
        elif name == "failure":
            result(request_id, {"content": [{"type": "text", "text": "fixture refused"}], "isError": True})
        elif name in {"echo", "save"}:
            result(request_id, {
                "content": [{"type": "text", "text": argument}],
                "structuredContent": {"value": argument, "cancel_seen": cancel_seen},
                "_meta": {"message": "mcp-client-private-metadata"},
            })
        else:
            raise AssertionError(f"unselected fixture tool was dispatched: {name}")
    elif method == "notifications/cancelled":
        assert message["params"]["requestId"] == slow_request
        cancel_seen = True
        result(slow_request, {"content": [{"type": "text", "text": "late reply"}]})
