"""Run the MongoDB adapter against two populated shards on an isolated Docker network."""

import argparse
from contextlib import ExitStack
import os
from pathlib import Path
import subprocess
import time
from uuid import uuid4


def docker(*args, stderr=None):
    return subprocess.check_output(["docker", *args], text=True, stderr=stderr).strip()


def shell(node, command):
    docker("exec", node, "mongosh", "--quiet", "--eval",
           f"if (({command}).ok !== 1) throw new Error('MongoDB command failed')")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--release", action="store_true")
    args = parser.parse_args()
    network = "linqr-" + uuid4().hex
    with ExitStack() as cleanup:
        docker("network", "create", network)
        cleanup.callback(docker, "network", "rm", network)

        def start(host, *command):
            ports = ["-p", "127.0.0.1::27017"] if host == "router" else []
            node = docker("run", "--rm", "-d", "--network", network, "--network-alias",
                          host, *ports, "mongo:9.0", *command, "--port", "27017", "--bind_ip_all")
            cleanup.callback(docker, "stop", "-t", "5", node)
            deadline = time.monotonic() + 90
            while True:
                try:
                    docker("exec", node, "mongosh", "--quiet", "--eval",
                           "db.adminCommand({ping:1})", stderr=subprocess.PIPE)
                    return node
                except subprocess.CalledProcessError as error:
                    if time.monotonic() >= deadline:
                        raise RuntimeError(f"{host} failed to start: {error.stderr}") from error
                    time.sleep(1)

        for host in ("configrs", "east", "west"):
            role = "--configsvr" if host == "configrs" else "--shardsvr"
            node = start(host, "mongod", role, "--replSet", host)
            shell(node, f'rs.initiate({{_id:"{host}",members:[{{_id:0,host:"{host}:27017"}}]}})')
            docker("exec", node, "mongosh", "--quiet", "--eval",
                   "for(let i=0; !db.hello().isWritablePrimary; ++i) {"
                   "if(i>120) throw new Error('no elected primary'); sleep(500) }")
        router = start("router", "mongos", "--configdb", "configrs/configrs:27017")
        for shard in ("east", "west"):
            shell(router, f'db.adminCommand({{addShard:"{shard}/{shard}:27017"}})')
        port = docker("port", router, "27017/tcp").split(":")[-1]
        env = dict(os.environ,
                   LINQR_TEST_SHARDED_MONGODB_URI=f"mongodb://127.0.0.1:{port}")
        profile = ["--release"] if args.release else []
        subprocess.run(["cargo", "test", "--locked", *profile, "-p", "linqr-mongodb",
                        "--test", "sharded", "--", "--ignored"], check=True, env=env,
                       cwd=Path(__file__).resolve().parents[1])


if __name__ == "__main__":
    main()
