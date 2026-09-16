"""Small TCP relay, compatible with the server's system Python 2.7/3.x."""
from __future__ import print_function
import argparse
import select
import socket
import threading
try:
    import socketserver
except ImportError:
    import SocketServer as socketserver

SLOTS = threading.BoundedSemaphore(16)
class Relay(socketserver.BaseRequestHandler):
    def handle(self):
        if not SLOTS.acquire(False):
            return
        upstream = None
        try:
            upstream = socket.create_connection(('127.0.0.1', 18089), 10)
            self.request.settimeout(30)
            upstream.settimeout(30)
            sockets = [self.request, upstream]
            while True:
                ready, _, _ = select.select(sockets, [], [], 210)
                if not ready:
                    return
                for source in ready:
                    data = source.recv(65536)
                    if not data:
                        return
                    (upstream if source is self.request else self.request).sendall(data)
        except (socket.error, OSError):
            pass
        finally:
            if upstream is not None:
                upstream.close()
            SLOTS.release()

class Server(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True

if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('--host', required=True)
    parser.add_argument('--port', type=int, default=18090)
    args = parser.parse_args()
    Server((args.host, args.port), Relay).serve_forever()
