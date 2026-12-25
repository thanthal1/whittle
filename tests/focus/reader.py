"""Reads small parts all over a file, from the disk and never from memory. Even a fast disk
keeps a program waiting that way."""
import mmap, os, random, sys
file = os.open(sys.argv[1], os.O_RDONLY | os.O_DIRECT)
parts = os.fstat(file).st_size // 4096
buffer = mmap.mmap(-1, 4096)
while True:
    os.preadv(file, [buffer], random.randrange(parts) * 4096)
