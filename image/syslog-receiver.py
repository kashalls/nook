"""A TLS syslog receiver for the image test.

serve CERT KEY CA OUT PORT: append everything that clients with a certificate
from CA send to 127.0.0.1:PORT to OUT.
check OUT: exit 1 unless OUT is whole RFC 5424 messages, framed by octet
counting, and print how many there are.
"""
import socket
import ssl
import sys
import threading


def serve(cert, key, ca, out, port):
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.load_cert_chain(cert, key)
    ctx.load_verify_locations(ca)
    ctx.verify_mode = ssl.CERT_REQUIRED
    srv = socket.create_server(("127.0.0.1", int(port)))

    def take(conn):
        try:
            with ctx.wrap_socket(conn, server_side=True) as s, open(out, "ab", buffering=0) as f:
                while data := s.recv(65536):
                    f.write(data)
        except (OSError, ssl.SSLError) as e:
            print(f"syslog-receiver: {e}", file=sys.stderr)

    while True:
        conn, _ = srv.accept()
        threading.Thread(target=take, args=(conn,), daemon=True).start()


def check(out):
    data = open(out, "rb").read()
    n = 0
    while data:
        length, sep, rest = data.partition(b" ")
        if not sep or not length.isdigit() or len(rest) < int(length):
            sys.exit(f"bad frame at message {n + 1}: {data[:60]!r}")
        msg, data = rest[: int(length)], rest[int(length):]
        if not (msg.startswith(b"<") and b">1 " in msg[:6]):
            sys.exit(f"not RFC 5424: {msg[:60]!r}")
        n += 1
    print(n)


if __name__ == "__main__":
    {"serve": serve, "check": check}[sys.argv[1]](*sys.argv[2:])
