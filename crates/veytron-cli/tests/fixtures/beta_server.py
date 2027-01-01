#!/usr/bin/env python3
"""Second standalone stdio MCP server fixture (distinct tool set).

Negotiates the compatibility protocol version it is told to offer and
exposes reverse/multiply tools plus one mem:// resource.
"""
import argparse
import json
import sys
import threading

parser = argparse.ArgumentParser()
parser.add_argument("--protocol", default="2025-06-18")
args = parser.parse_args()

write_lock = threading.Lock()


def send(message):
    with write_lock:
        sys.stdout.write(json.dumps(message) + "\n")
        sys.stdout.flush()


def reply(req_id, result):
    send({"jsonrpc": "2.0", "id": req_id, "result": result})


TOOLS = [
    {"name": "reverse", "description": "Reverse text",
     "inputSchema": {"type": "object",
                     "properties": {"text": {"type": "string"}},
                     "required": ["text"], "additionalProperties": False}},
    {"name": "multiply", "description": "Multiply two numbers",
     "inputSchema": {"type": "object",
                     "properties": {"a": {"type": "number"},
                                    "b": {"type": "number"}},
                     "required": ["a", "b"], "additionalProperties": False},
     "outputSchema": {"type": "object",
                      "properties": {"product": {"type": "number"}},
                      "required": ["product"], "additionalProperties": False}},
]


def handle(message):
    method = message.get("method")
    req_id = message.get("id")
    params = message.get("params") or {}
    if method == "initialize":
        reply(req_id, {
            "protocolVersion": args.protocol,
            "capabilities": {"tools": {}, "resources": {}},
            "serverInfo": {"name": "beta-fixture", "version": "0.9.0"},
        })
    elif method == "ping":
        reply(req_id, {})
    elif method == "tools/list":
        reply(req_id, {"tools": TOOLS})
    elif method == "tools/call":
        name = params.get("name")
        arguments = params.get("arguments") or {}
        if name == "reverse":
            text = arguments.get("text", "")[::-1]
            reply(req_id, {"content": [{"type": "text", "text": text}],
                           "isError": False})
        elif name == "multiply":
            product = arguments["a"] * arguments["b"]
            reply(req_id, {"content": [{"type": "text", "text": str(product)}],
                           "structuredContent": {"product": product},
                           "isError": False})
        else:
            send({"jsonrpc": "2.0", "id": req_id,
                  "error": {"code": -32602, "message": "unknown tool"}})
    elif method == "resources/list":
        reply(req_id, {"resources": [
            {"uri": "mem://beta/note", "name": "note",
             "description": "Beta note", "mimeType": "text/plain"}]})
    elif method == "resources/templates/list":
        reply(req_id, {"resourceTemplates": []})
    elif method == "resources/read":
        uri = params.get("uri", "")
        reply(req_id, {"contents": [{"uri": uri, "mimeType": "text/plain",
                                     "text": "beta note content"}]})
    elif method and method.startswith("notifications/"):
        pass
    elif req_id is not None:
        send({"jsonrpc": "2.0", "id": req_id,
              "error": {"code": -32601, "message": "method not found"}})


def main():
    for line in sys.stdin:
        line = line.strip()
        if line:
            threading.Thread(target=handle, args=(json.loads(line),),
                             daemon=True).start()


if __name__ == "__main__":
    main()
