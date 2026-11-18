"""The test host's HTTPS servers, started by `cargo xtask test`/`bench`. Usage:
  tls-test-server.py <cert dir>
Serves GET /bytes/<n> (n bytes of "x") on 127.0.0.1, one port per certificate in <cert dir>:
  18443 good.pem (the test CA, for 10.0.2.2)   18444 wrong.pem (the test CA, another name)
  18445 self.pem (self-signed)                 18446 other.pem (an unknown CA)
Exits when its stdin closes (xtask ended)."""
import os, socket, ssl, sys, threading

PORTS = {18443: "good", 18444: "wrong", 18445: "self", 18446: "other"}


def serve_one(conn):
    try:
        conn.settimeout(10)
        head = b""
        while b"\r\n\r\n" not in head:
            chunk = conn.recv(4096)
            if not chunk:
                return
            head += chunk
        path = head.split()[1].decode()
        n = int(path.split("/bytes/")[1]) if "/bytes/" in path else 0
        conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: %d\r\nConnection: close\r\n\r\n" % n)
        block = b"x" * 65536
        while n:
            k = min(n, len(block))
            conn.sendall(block[:k])
            n -= k
        conn.unwrap()
    except (OSError, ValueError, IndexError):
        pass  # bad certificates make the client hang up during the handshake
    finally:
        conn.close()


def listen(port, name, certs):
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(os.path.join(certs, name + ".pem"), os.path.join(certs, name + ".key"))
    server = socket.socket()
    server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    server.bind(("127.0.0.1", port))
    server.listen(16)
    while True:
        raw, _ = server.accept()
        try:
            conn = context.wrap_socket(raw, server_side=True)
        except (OSError, ssl.SSLError):
            raw.close()
            continue
        threading.Thread(target=serve_one, args=(conn,), daemon=True).start()


for port, name in PORTS.items():
    threading.Thread(target=listen, args=(port, name, sys.argv[1]), daemon=True).start()
print("tls-test-server: ready", flush=True)
sys.stdin.read()
