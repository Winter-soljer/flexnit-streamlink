"""Generate a valid .torrent whose swarm does not exist.

Metadata is valid (so `prepare` succeeds from the .torrent over HTTP), but the
infohash belongs to nobody, and there are no trackers. With DHT disabled the
engine has no peer to ask for pieces -> the stream read should block forever.
"""

import hashlib
import os
import sys


def bencode(o):
    if isinstance(o, int):
        return b"i" + str(o).encode() + b"e"
    if isinstance(o, bytes):
        return str(len(o)).encode() + b":" + o
    if isinstance(o, str):
        return bencode(o.encode())
    if isinstance(o, list):
        return b"l" + b"".join(bencode(x) for x in o) + b"e"
    if isinstance(o, dict):
        items = sorted(o.items(), key=lambda kv: kv[0])
        return b"d" + b"".join(bencode(k) + bencode(v) for k, v in items) + b"e"
    raise TypeError(type(o))


def main(out_path: str) -> None:
    length = 10 * 1024 * 1024
    piece_len = 256 * 1024
    n = (length + piece_len - 1) // piece_len
    # Random piece hashes: the content is real to the protocol, but nobody has it.
    pieces = os.urandom(20 * n)

    info = {
        b"length": length,
        b"name": b"dead.mp4",
        b"piece length": piece_len,
        b"pieces": pieces,
    }
    infohash = hashlib.sha1(bencode(info)).hexdigest()
    torrent = {b"info": info}

    with open(out_path, "wb") as f:
        f.write(bencode(torrent))

    print(infohash)


if __name__ == "__main__":
    main(sys.argv[1])
