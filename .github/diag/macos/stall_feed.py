import socket, sys, threading, time

host, port, log = sys.argv[1], int(sys.argv[2]), sys.argv[3]
held = []
server = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
server.bind((host, port))
server.listen(16)
with open(log, "a", buffering=1) as out:
    out.write(f"{time.strftime('%H:%M:%S')} listening on {host}:{port}\n")
    while True:
        conn, peer = server.accept()
        held.append(conn)
        out.write(f"{time.strftime('%H:%M:%S')} accepted {peer[0]}:{peer[1]} and never answering\n")
