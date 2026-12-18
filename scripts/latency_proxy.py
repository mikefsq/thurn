"""TCP proxy for sync benchmarks. Delay traffic in each direction while preserving
byte order. MBIT optionally limits bandwidth in each direction.
usage: latency_proxy.py LISTEN_PORT TARGET_PORT DELAY_MS [MBIT]  (MBIT: bandwidth cap per direction)"""
import asyncio, sys, time

LISTEN, TARGET, DELAY = int(sys.argv[1]), int(sys.argv[2]), float(sys.argv[3]) / 1000
RATE = float(sys.argv[4]) * 125000 if len(sys.argv) > 4 else 0  # bytes per second


async def pipe(reader, writer):
    q = asyncio.Queue()

    async def deliver():
        free_at = 0.0  # Earliest time another chunk can use the bandwidth-limited link.
        while True:
            due, data = await q.get()
            if data is None:
                break
            if RATE:
                free_at = max(free_at, time.monotonic()) + len(data) / RATE
                due = max(due, free_at)
            wait = due - time.monotonic()
            if wait > 0:
                await asyncio.sleep(wait)
            writer.write(data)
            await writer.drain()
        writer.close()

    task = asyncio.create_task(deliver())
    try:
        while data := await reader.read(65536):
            q.put_nowait((time.monotonic() + DELAY, data))
    finally:
        q.put_nowait((0, None))
        await task


async def handle(cr, cw):
    try:
        sr, sw = await asyncio.open_connection("127.0.0.1", TARGET)
    except OSError as e:
        print(f"IMAP proxy: {e}", file=sys.stderr)
        cw.close()
        return
    await asyncio.gather(pipe(cr, sw), pipe(sr, cw), return_exceptions=True)


async def main():
    server = await asyncio.start_server(handle, "127.0.0.1", LISTEN)
    print(server.sockets[0].getsockname()[1], flush=True)
    async with server:
        await server.serve_forever()

asyncio.run(main())
