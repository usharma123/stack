"""Runs the fakes in forks of one process: a start of Python costs more than all that a fake does.

It prints the port it listens on, and ends when the program that started it has ended. A connection sends
the value of STACK_DRIVER and a line with the words of a command, such as `backend.py DIRECTORY`, each ended by a
newline, then a question and a zero byte. It gets the exit code, a newline and what the command said, or
nothing if the command ended without a word.
"""

import io
import os
import pathlib
import socketserver
import sys
import traceback

import backend
import engine

COMMANDS = {"backend.py": backend.main, "engine.py": engine.main}


class Command(socketserver.StreamRequestHandler):
    def handle(self):
        os.environ["STACK_DRIVER"] = self.rfile.readline().decode().rstrip("\n")
        sys.argv = self.rfile.readline().decode().split()
        question = b""
        while not question.endswith(b"\0"):
            question += self.rfile.read1() or b"\0"
        sys.stdin, sys.stdout = io.StringIO(question[:-1].decode()), io.StringIO()
        code = 0
        try:
            COMMANDS[pathlib.Path(sys.argv[0]).name]()
        except SystemExit as end:
            code = int(end.code is not None)
            print(end.code or "", end="")
        self.wfile.write(f"{code}\n{sys.stdout.getvalue()}".encode())


class Server(socketserver.ForkingTCPServer):
    request_queue_size = 128
    starter = os.getppid()

    def handle_error(self, request, client_address):
        request.sendall(f"1\n{traceback.format_exc()}".encode())

    def service_actions(self):
        super().service_actions()
        if os.getppid() != self.starter:
            sys.exit()


if __name__ == "__main__":
    with Server(("127.0.0.1", 0), Command) as server:
        print(server.server_address[1], flush=True)
        os.dup2(os.open(os.devnull, os.O_WRONLY), 2)
        server.serve_forever(0.1)
