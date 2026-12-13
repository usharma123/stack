"""Loopback HTTP fixtures. As a script, serve the working directory on the given port."""
import http.server
import socketserver
import sys


class HTTPServer(http.server.HTTPServer):
    def server_bind(self):
        # HTTPServer looks up our own address before listen(), which can take 35 s on CI.
        # TCPServer records the actual address, including the port chosen for port zero.
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = self.server_address


class ThreadingHTTPServer(socketserver.ThreadingMixIn, HTTPServer):
    daemon_threads = True


if __name__ == "__main__":
    http.server.test(HandlerClass=http.server.SimpleHTTPRequestHandler, ServerClass=ThreadingHTTPServer,
                     bind="127.0.0.1", port=int(sys.argv[1]))
