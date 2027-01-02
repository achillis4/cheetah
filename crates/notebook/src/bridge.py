# Runs a Jupyter kernel for Cheetah: one JSON message per line, in and out.
import json
import queue
import sys
import threading

out_lock = threading.Lock()


def send(**message):
    with out_lock:
        sys.stdout.write(json.dumps(message) + "\n")
        sys.stdout.flush()


try:
    from jupyter_client.manager import start_new_kernel
    import ipykernel  # noqa: F401
except ImportError:
    send(type="missing")
    sys.exit(0)

manager, client = start_new_kernel(kernel_name="python3", cwd=sys.argv[1])
requests = queue.Queue()
restarted = threading.Event()


def read_requests():
    for line in sys.stdin:
        request = json.loads(line)
        # These act on a cell that is running, so they can't wait behind it.
        if request["type"] == "interrupt":
            manager.interrupt_kernel()
        elif request["type"] == "restart":
            restarted.set()
            requests.put(request)
        else:
            requests.put(request)
    requests.put(None)


threading.Thread(target=read_requests, daemon=True).start()
send(type="ready")


def run(cell, code):
    message_id = client.execute(code, allow_stdin=False)
    while not restarted.is_set():
        try:
            message = client.get_iopub_msg(timeout=0.2)
        except queue.Empty:
            if not manager.is_alive():
                send(type="error", message="The kernel stopped.")
                break
            continue
        if message["parent_header"].get("msg_id") != message_id:
            continue
        kind = message["msg_type"]
        content = message["content"]
        if kind == "status" and content["execution_state"] == "idle":
            break
        elif kind == "execute_input":
            send(type="count", id=cell, count=content["execution_count"])
        elif kind == "clear_output":
            send(type="clear", id=cell)
        elif kind in ("stream", "display_data", "execute_result", "error"):
            content.pop("transient", None)
            send(type="output", id=cell, output=dict(content, output_type=kind))
    send(type="done", id=cell)


try:
    while True:
        request = requests.get()
        if request is None:
            break
        if request["type"] == "restart":
            # Cells that were waiting belonged to the old kernel.
            manager.restart_kernel(now=True)
            client.wait_for_ready(timeout=60)
            restarted.clear()
            send(type="ready")
        elif restarted.is_set():
            send(type="done", id=request["id"])
        else:
            run(request["id"], request["code"])
finally:
    client.stop_channels()
    manager.shutdown_kernel(now=True)
