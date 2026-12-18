"""A framework-free reference gateway between a web backend and `borrild`.

`core.Gateway` maps an authenticated principal to its own session and exposes
send, follow, pending, answer and cancel. `asgi.GatewayApp` serves those as
JSON routes and a server-sent event stream from any ASGI server. Neither uses
anything but the names `borril` and `borril.wire` export.
"""
