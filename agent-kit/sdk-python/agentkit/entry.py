"""应用入口：Python 进程拉起 Rust 基座，注册扩展实现，并经控制连接下发任务。

生命周期：start() 拉起基座子进程（带随机口令）→ 读到 AGENT_KIT_READY 行拿到端口
→ 扩展连入 → 控制连接连入。close() 请求基座退出并回收子进程；
Python 进程被强杀时，基座因 stdin 管道关闭而自行退出。
"""
from __future__ import annotations

import os
import secrets
import subprocess
import sys
import threading
import time
from dataclasses import dataclass
from typing import Any, Dict, List, Optional, Callable, Tuple

from .protocol import Envelope, Kind, read_frame, write_frame
from .runtime import PluginRuntime


def _find_embedded_base() -> Optional[str]:
    """查找 pip install 时嵌入的基座二进制。"""
    import agentkit as _pkg
    pkg_dir = os.path.dirname(_pkg.__file__)
    for name in ("agent-kit", "agent-kit.exe"):
        candidate = os.path.join(pkg_dir, "bin", name)
        if os.path.isfile(candidate) and os.access(candidate, os.X_OK):
            return candidate
    return None


class AgentException(RuntimeError):
    """基座返回的错误（error.code + error.message）。"""

    def __init__(self, code: str, message: str):
        super().__init__("%s: %s" % (code, message))
        self.code = code


@dataclass
class RunResult:
    """一次运行（或恢复）的结果。"""

    run_id: str
    session_id: str
    status: str
    answer: Optional[str]
    steps: int
    events: List[Dict[str, Any]]
    resume_token: Optional[str]
    suspended_reason: Optional[str]

    @staticmethod
    def from_dict(d: Dict[str, Any]) -> "RunResult":
        return RunResult(
            run_id=d.get("run_id") or "",
            session_id=d.get("session_id") or "",
            status=d.get("status") or "",
            answer=d.get("answer"),
            steps=int(d.get("steps") or 0),
            events=list(d.get("events") or []),
            resume_token=d.get("resume_token"),
            suspended_reason=d.get("suspended_reason"),
        )

    def suspended(self) -> bool:
        return self.status == "suspended"

    def finished(self) -> bool:
        return self.status == "finished"


class ControlClient:
    """控制连接：应用入口经它向基座下发任务。

    读循环按请求 id 分发响应，写端加锁——同一连接上可并发 ``run()``，
    ``cancel(run_id)`` 也可以在 run 等待结果期间送达。

    断线恢复：hello 带稳定 ``session_id``，连接失败/断开后按指数退避重连，
    并用**原请求 id + 原 payload** 重放。内核的请求幂等表保证不会重复启动 run；
    重连后的重放会取回原运行结果（运行中则等待）。旧基座不识别 session_id 时
    行为不变：断开即失败，由调用方决定是否重试。
    """

    def __init__(self, host: str, port: int, token: Optional[str], tls: bool,
                 tls_insecure: bool, session_id: str):
        self._host = host
        self._port = port
        self._token = token
        self._tls = tls
        self._tls_insecure = tls_insecure
        self._session_id = session_id
        self._sock = None
        self._generation = 0
        self._seq = 0
        self._seq_lock = threading.Lock()
        self._write_lock = threading.Lock()
        self._pending_lock = threading.Lock()
        self._conn_lock = threading.RLock()
        # id -> (唤醒事件, 结果槽)；结果槽由读线程填 response 或 error。
        self._pending: Dict[str, Tuple[threading.Event, Dict[str, Any]]] = {}
        self._closing = False
        self._server_info: Dict[str, Any] = {}
        self._resumable = False
        self._ensure_connected()

    @staticmethod
    def connect(host: str, port: int, token: Optional[str], tls: bool = False,
                tls_insecure: bool = False) -> "ControlClient":
        session_id = "s-" + secrets.token_hex(8)
        return ControlClient(host, port, token, tls, tls_insecure, session_id)

    # -- 连接管理 ---------------------------------------------------------

    def _open_socket(self):
        """建立一条新连接并完成 control 握手；返回 socket。"""
        import socket as _socket
        sock = _socket.create_connection((self._host, self._port), timeout=3.0)
        # 握手阶段用短超时：重连到“还在 listen 但已无人 accept”的端口时不能永久阻塞。
        sock.settimeout(5.0)
        sock.setsockopt(_socket.IPPROTO_TCP, _socket.TCP_NODELAY, 1)
        if self._tls:
            import ssl as _ssl
            ctx = _ssl.create_default_context()
            if self._tls_insecure:
                ctx.check_hostname = False
                ctx.verify_mode = _ssl.CERT_NONE
            sock = ctx.wrap_socket(sock, server_hostname=self._host)
        hello = {"protocol": 1, "role": "control", "plugin": "entry",
                 "session_id": self._session_id}
        if self._token is not None:
            hello["token"] = self._token
        try:
            write_frame(sock, Envelope.hello("hello-control", hello))
            ack = read_frame(sock)
        except Exception:
            sock.close()
            raise
        if ack is None:
            sock.close()
            raise ConnectionError("control handshake failed: connection closed")
        if ack.kind is not Kind.HELLO_ACK:
            sock.close()
            raise AgentException("handshake_failed", "expected hello_ack")
        payload = ack.payload or {}
        if self._closing:
            sock.close()
            raise ConnectionError("control connection closed")
        err = payload.get("error")
        if err:
            sock.close()
            raise AgentException("handshake_failed", "base refused control connection: %s" % err)
        sock.settimeout(None)  # 长连接：等待响应/事件不设 socket 级超时
        self._server_info = payload.get("server") or {}
        self._resumable = bool(payload.get("resumable"))
        return sock

    def _connect_locked(self) -> None:
        """调用方持有 _conn_lock。"""
        sock = self._open_socket()
        self._generation += 1
        generation = self._generation
        old = self._sock
        self._sock = sock
        if old is not None:
            try:
                import socket as _socket
                old.shutdown(_socket.SHUT_RDWR)
            except OSError:
                pass
            try:
                old.close()
            except OSError:
                pass
        threading.Thread(target=self._read_loop, args=(sock, generation), daemon=True,
                         name="agentkit-control").start()

    def _ensure_connected(self, failed_generation: Optional[int] = None) -> int:
        """确保有一条可用连接。failed_generation 与当前代次不同说明别的线程已重连。"""
        with self._conn_lock:
            if self._closing:
                raise ConnectionError("control connection closed")
            if self._sock is not None and (
                failed_generation is None or self._generation != failed_generation
            ):
                return self._generation
            self._connect_locked()
            return self._generation

    def _read_loop(self, sock, generation: int) -> None:
        try:
            while True:
                env = read_frame(sock)
                if env is None:
                    self._fail_pending_if_current(
                        generation, ConnectionError("base closed the control connection"))
                    return
                if env.kind is not Kind.RESPONSE:
                    continue  # 事件帧：run 响应 payload 里已带完整事件集
                with self._pending_lock:
                    waiter = self._pending.pop(env.id, None)
                if waiter is not None:
                    event, slot = waiter
                    slot["response"] = env
                    event.set()
        except Exception as e:  # noqa: BLE001 - 读线程必须唤醒所有等待者
            self._fail_pending_if_current(
                generation, e if isinstance(e, ConnectionError) else ConnectionError(str(e)))
        finally:
            # 只清自己这一代的 socket；新连接已替换时不能误清。
            with self._conn_lock:
                if self._generation == generation and self._sock is sock:
                    self._sock = None

    def _fail_pending_if_current(self, generation: int, err: Exception) -> None:
        # 旧连接的读线程晚于新连接失败时，不能清掉新连接上的等待者。
        if generation != self._generation:
            return
        self._fail_pending(err)

    def _fail_pending(self, err: Exception) -> None:
        with self._pending_lock:
            waiters = list(self._pending.values())
            self._pending.clear()
        for event, slot in waiters:
            slot["error"] = err
            event.set()

    # -- 请求 -------------------------------------------------------------

    def _call(self, method: str, payload: Dict[str, Any]) -> Envelope:
        with self._seq_lock:
            self._seq += 1
            req_id = "r%d" % self._seq
        return self._call_with_id(req_id, method, payload)

    def _call_with_id(self, req_id: str, method: str, payload: Dict[str, Any]) -> Envelope:
        attempts = 10
        last: Optional[Exception] = None
        for attempt in range(attempts):
            if self._closing:
                raise ConnectionError("control connection closed")
            try:
                generation = self._ensure_connected()
            except AgentException:
                raise
            except OSError as e:
                last = e
                if attempt + 1 < attempts and self._resumable:
                    time.sleep(min(0.1 * (2 ** attempt), 5.0))
                    continue
                raise
            event = threading.Event()
            slot: Dict[str, Any] = {}
            req = Envelope(id=req_id, kind=Kind.REQUEST, slot="agent",
                           method=method, payload=payload)
            with self._pending_lock:
                self._pending[req_id] = (event, slot)
            try:
                with self._write_lock:
                    write_frame(self._sock, req)
            except OSError as e:
                with self._pending_lock:
                    self._pending.pop(req_id, None)
                last = e
                if attempt + 1 < attempts and self._resumable:
                    try:
                        self._ensure_connected(generation)
                    except OSError:
                        pass  # 下一轮循环还会再试
                    time.sleep(min(0.1 * (2 ** attempt), 5.0))
                    continue
                raise
            event.wait()
            err = slot.get("error")
            if err is not None:
                last = err if isinstance(err, Exception) else ConnectionError(str(err))
                # 连接类错误：重连后原样重放同一个请求 id（内核幂等）。
                if isinstance(last, OSError) and attempt + 1 < attempts and self._resumable:
                    try:
                        self._ensure_connected(generation)
                    except OSError:
                        pass
                    time.sleep(min(0.1 * (2 ** attempt), 5.0))
                    continue
                raise last
            resp = slot["response"]
            if resp.error is not None:
                raise AgentException(resp.error.code, resp.error.message)
            return resp
        raise ConnectionError("control call failed after retries: %s" % last)

    def server_info(self) -> Dict[str, Any]:
        """hello_ack 的 server 块（version/protocol/features）；旧基座为空。"""
        return dict(self._server_info)

    def resumable(self) -> bool:
        return self._resumable

    def session_id(self) -> str:
        return self._session_id

    def run(self, input_text: str, profile: Optional[str] = None,
            session_id: Optional[str] = None, roles: Optional[List[str]] = None,
            continue_session: bool = False) -> RunResult:
        payload: Dict[str, Any] = {"input": input_text}
        if profile is not None:
            payload["profile"] = profile
        if session_id is not None:
            payload["session_id"] = session_id
        if roles:
            payload["roles"] = list(roles)
        if continue_session:
            payload["continue_session"] = True
        return RunResult.from_dict(self._call("run", payload).payload or {})

    def resume(self, resume_token: str, approve: bool) -> RunResult:
        return RunResult.from_dict(self._call("resume", {"resume_token": resume_token, "approve": approve}).payload or {})

    def scratch_put(self, session_id: str, namespace: str, value: Any) -> None:
        self._call("scratch_put", {"session_id": session_id, "namespace": namespace, "value": value})

    def scratch_get(self, session_id: str, namespace: str) -> Any:
        return (self._call("scratch_get", {"session_id": session_id, "namespace": namespace}).payload or {}).get("value")

    def list_runs(self):
        return self._call("list_runs", {}).payload or {}

    def cancel(self, run_id: str) -> bool:
        """取消一个活跃运行（协作式：下一步边界生效）。"""
        return bool((self._call("cancel", {"run_id": run_id}).payload or {}).get("cancelled"))

    def status(self):
        return self._call("status", {}).payload or {}

    def shutdown(self) -> None:
        try:
            self._call("shutdown", {})
        except (OSError, ConnectionError, AgentException):
            pass  # 基座可能已退出

    def close(self) -> None:
        # shutdown 先于 close：读线程可能正阻塞在 recv，单纯 close 不会唤醒它
        # （Linux 上已关闭 fd 的阻塞读仍可能等到数据/超时）。
        self._closing = True
        with self._conn_lock:
            sock = self._sock
            self._sock = None
        if sock is not None:
            try:
                import socket as _socket
                sock.shutdown(_socket.SHUT_RDWR)
            except OSError:
                pass
            try:
                sock.close()
            except OSError:
                pass
        self._fail_pending(ConnectionError("control connection closed"))


class AgentKit:
    """用法：

        plugin = PluginRuntime("my-plugin", llm=MyLlm(), tools=[MyTool()])
        with AgentKit(manifest="manifest.json", plugin=plugin, base="agent-kit").start() as kit:
            print(kit.run("hello").answer)
    """

    def __init__(self, manifest: str, plugin: Optional[PluginRuntime] = None,
                 base: Optional[str] = None, startup_timeout_s: float = 15.0,
                 tls: bool = False, tls_insecure: bool = False):
        self.manifest_path = manifest
        self.plugin = plugin
        self.base_path = base
        self.startup_timeout_s = startup_timeout_s
        self.tls = tls
        self.tls_insecure = tls_insecure
        self._proc: Optional[subprocess.Popen] = None
        self._control: Optional[ControlClient] = None
        self._closing = False
        self._plugin_conn: Optional[tuple] = None

    def start(self) -> "AgentKit":
        if not os.path.isfile(self.manifest_path):
            raise FileNotFoundError("manifest not found: %s" % self.manifest_path)
        base = self.base_path or os.environ.get("AGENT_KIT_BASE") or _find_embedded_base()
        if not base:
            raise ValueError(
                "Rust base binary not found: use base=..., AGENT_KIT_BASE, or pip install with wheel"
            )
        if not os.path.isfile(base) or not os.access(base, os.X_OK):
            raise FileNotFoundError("base binary not found or not executable: %s" % base)

        token = secrets.token_hex(16)
        env = dict(os.environ, AGENT_KIT_TOKEN=token)
        # stdin 保持打开：进程消失（含被强杀）时管道关闭，基座自行退出。
        self._proc = subprocess.Popen(
            [base, "serve", "--manifest", self.manifest_path,
             "--listen", "127.0.0.1:0", "--exit-on-stdin-eof"],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=None, env=env)

        try:
            addr = self._await_ready(self._proc)
            host, _, port = addr.rpartition(":")
            if self.plugin is not None:
                self.plugin.connect(host, int(port), token, retry_for_s=5.0, tls=self.tls, tls_insecure=self.tls_insecure)
                self._plugin_conn = (host, int(port), token)
                t = threading.Thread(target=self._serve_quietly, daemon=True, name="agentkit-plugin")
                t.start()
            self._control = ControlClient.connect(host, int(port), token, tls=self.tls, tls_insecure=self.tls_insecure)
            return self
        except Exception:
            self._proc.kill()
            raise

    def _serve_quietly(self) -> None:
        """服务循环：连接断开心跳超时/传输错误）后自动重连并重新握手，直到 close()。

        基座进程已退出或用户调用 close() 时收尾；重连采用指数退避（100ms → 5s）。
        """
        backoff = 0.1
        while not self._closing:
            try:
                self.plugin.serve()
            except (OSError, ConnectionError):
                pass  # 连接关闭，走重连
            if self._closing or self._proc is None or self._plugin_conn is None:
                return
            if self._proc.poll() is not None:
                return  # 基座已退出，没有可重连的目标
            try:
                host, port, token = self._plugin_conn
                self.plugin.connect(host, port, token, retry_for_s=0.5,
                                    tls=self.tls, tls_insecure=self.tls_insecure)
                backoff = 0.1
            except (OSError, ConnectionError):
                time.sleep(backoff)
                backoff = min(backoff * 2, 5.0)

    def _await_ready(self, proc: subprocess.Popen) -> str:
        got: Dict[str, str] = {}
        err = {}

        def reader():
            try:
                for raw in proc.stdout:  # type: ignore[union-attr]
                    line = raw.decode("utf-8", "replace").rstrip("\n")
                    if line.startswith("AGENT_KIT_READY "):
                        got["addr"] = line[len("AGENT_KIT_READY "):].strip()
                        return
                    sys.stderr.write("[base stdout] %s\n" % line)
            except Exception as e:  # noqa: BLE001
                err["e"] = repr(e)
            err.setdefault("e", "base exited before it was ready")

        t = threading.Thread(target=reader, daemon=True)
        t.start()
        deadline = time.monotonic() + self.startup_timeout_s
        while time.monotonic() < deadline:
            if "addr" in got:
                return got["addr"]
            if "e" in err:
                raise RuntimeError(err["e"])
            if self._proc is not None and self._proc.poll() is not None and "addr" not in got:
                # 进程已退出且没打印过 READY；再等一小会让 reader 收尾
                t.join(0.5)
                if "addr" in got:
                    return got["addr"]
                raise RuntimeError("base exited before it was ready (code %s)" % self._proc.returncode)
            time.sleep(0.05)
        raise TimeoutError("base did not become ready within %ss" % self.startup_timeout_s)

    # ---- 任务 API ----

    def run(self, input_text: str, profile: Optional[str] = None,
            session_id: Optional[str] = None, roles: Optional[List[str]] = None,
            continue_session: bool = False) -> RunResult:
        return self._control.run(input_text, profile, session_id, roles, continue_session)

    def resume(self, resume_token: str, approve: bool) -> RunResult:
        return self._control.resume(resume_token, approve)

    def scratch_put(self, session_id: str, namespace: str, value: Any) -> None:
        self._control.scratch_put(session_id, namespace, value)

    def scratch_get(self, session_id: str, namespace: str) -> Any:
        return self._control.scratch_get(session_id, namespace)

    def list_runs(self) -> Dict[str, Any]:
        """列举基座内全部活跃运行（running/suspended）。

        返回 {"runs": [{run_id, profile, depth, parent_run_id, session_id, status, steps}]}。
        多 Agent 寻址入口：对目标 run_id 用 team_note_write to= 发消息（自动注入其上下文）。"""
        return self._control.list_runs()

    def cancel(self, run_id: str) -> bool:
        """取消一个活跃运行（协作式：下一步边界生效）。"""
        return self._control.cancel(run_id)

    def status(self) -> Dict[str, Any]:
        """健康检查:返回基座状态(status/in_flight/events_total/uptime_secs/version)。"""
        return self._control.status()

    def base_pid(self) -> int:
        if self._proc is None:
            raise RuntimeError("not started")
        return self._proc.pid

    # ---- 生命周期 ----

    def __enter__(self) -> "AgentKit":
        return self

    def __exit__(self, *exc) -> None:
        self.close()

    def evaluate(
        self,
        tasks: "List[Dict[str, Any]]",
        k: int = 1,
        judge: "Optional[Callable[[str, str], bool]]" = None,
        profile: "Optional[str]" = None,
    ) -> Dict[str, Any]:
        """入口侧批量评测：对每个任务跑 k 次，按 expect 判分并聚合 Pass@k / Pass^k。

        expect 前缀：contains(缺省)/exact:/starts:/ends:；`judge:<标准>` 走 judge 回调
        （(criteria, answer) -> bool——把 SDK 的 llm 适配器包成回调传进来即可）。
        任务 profile 为空串视同未设置（三语言一致的约定，回退本方法参数/默认）。

        注意：只调用 run()，不会自动 resume；任务集中含审批任务时，请在 run 外层
        自动批准（见 docs/operations/real-model-validation.md 的 AutoApproveKit），
        否则 suspended 的 run 会以空 answer 参与判分。
        返回 {"summary": {...}, "tasks": [...]}。"""
        if k < 1:
            raise ValueError("k must be >= 1")

        def verify(expect: str, answer: str) -> "Tuple[bool, str]":
            if expect.startswith("judge:"):
                if judge is None:
                    return False, "judge requested but no judge callable provided"
                try:
                    return bool(judge(expect[len("judge:"):].strip(), answer)), "judge"
                except Exception as e:  # noqa: BLE001
                    return False, f"judge error: {e!r}"
            a = answer.strip()
            for prefix, fn in (
                ("exact:", lambda x, y: x == y.strip()),
                ("starts:", lambda x, y: y.startswith(x)),
                ("ends:", lambda x, y: y.endswith(x)),
                ("contains:", lambda x, y: x in y),
            ):
                if expect.startswith(prefix):
                    return fn(expect[len(prefix):], a), prefix[:-1]
            return expect in a, "contains"

        task_reports = []
        any_pass = 0
        all_pass = 0
        total_runs = 0
        for i, task in enumerate(tasks):
            expect = task.get("expect") or ""
            runs = []
            for _ in range(k):
                rr = self.run(task.get("input") or "", profile=task.get("profile") or profile)
                answer = rr.answer or ""
                passed, how = verify(expect, answer)
                runs.append({"pass": passed, "steps": rr.steps, "status": rr.status, "how": how})
                total_runs += 1
            pak = 1.0 if any(r["pass"] for r in runs) else 0.0
            phk = 1.0 if all(r["pass"] for r in runs) else 0.0
            any_pass += int(pak > 0)
            all_pass += int(phk > 0)
            task_reports.append({"name": task.get("name"), "input": task.get("input"),
                                 "expect": expect, "runs": runs, "pass_at_k": pak, "pass_hat_k": phk})
        n = len(tasks)
        return {
            "summary": {
                "tasks": n, "runs": total_runs,
                "pass_at_k": any_pass / n if n else 0.0,
                "pass_hat_k": all_pass / n if n else 0.0,
            },
            "tasks": task_reports,
        }

    def close(self) -> None:
        # 先停重连：插件的服务线程看到 _closing 后不再尝试连接。
        self._closing = True
        if self._control is not None:
            self._control.shutdown()
            self._control.close()
            self._control = None
        if self.plugin is not None:
            self.plugin.close()
        if self._proc is not None:
            try:
                if self._proc.stdin:
                    self._proc.stdin.close()
            except OSError:
                pass
            try:
                self._proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                self._proc.kill()
                try:
                    self._proc.wait(timeout=2)
                except subprocess.TimeoutExpired:
                    pass
            self._proc = None
