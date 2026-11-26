"""Measure v1 stroke handoff and pan on a synthetic board in Chrome."""

# ruff: noqa: E501  # Embedded JavaScript and CDP expressions

import asyncio
import functools
import http.server
import os
import subprocess
import tempfile
import threading
from pathlib import Path

import httpx
from websockets.asyncio.client import connect

from tests.integration.test_ui import UI

root = Path.cwd()

js = """<script>
const q = new URLSearchParams(location.search)
const delay = +q.get('delay'), num = +q.get('num')
const players=[{id:'p1',nickname:'Host'}]
const room={code:'ABCD1234',phase:'PLAYING',revision:1,member_id:'p1',host_id:'p1',players}
let snap={...room,game_id:'test',active_player_id:'p1',turn_order:['p1'],deck_count:0,
 discarded_count:0,case:{id:'x',meta:{title:'Test'}},intro:{text:'',public_goal:''},
 published:[],finish_proposed_by:null,answers:[],assets:[],private:{hand:[],assets:[]},
 board:{objects:Array.from({length:num},(_,i)=>({id:'existing'+i,version:1,kind:'stroke',
 payload:{points:Array.from({length:256},(_,j)=>({x:j+1400,y:1000+i}))}}))}}
window.fetch = async (path,opt) => {
 let body=[]
 if(path.endsWith('/sessions')) body={csrf_token:'mock',rooms:[room]}
 if(path.endsWith('/ABCD1234')) body=room
 if(path.endsWith('/snapshot')) {if(snap.revision>1) await new Promise(r=>setTimeout(r,delay));body=snap}
 if(path.endsWith('/actions')) {
  await new Promise(r=>setTimeout(r,delay))
  const p=JSON.parse(opt.body).payload
  snap={...snap,revision:2,board:{objects:[...snap.board.objects,{id:p.object_id,version:1,kind:'stroke',payload:{points:p.points}}]}}
  body={revision:2}
 }
 return new Response(JSON.stringify(body),{headers:{'Content-Type':'application/json'}})
}
window.WebSocket=class {
 static OPEN=1
 readyState=1
 constructor(){setTimeout(()=>this.msg('hello',1),0)}
 msg(type,revision){this.onmessage?.({data:JSON.stringify({type,revision,protocol_version:1})})}
 send(raw){const m=JSON.parse(raw);if(m.type==='resume')setTimeout(()=>this.msg('synced',m.revision),0)}
 close(){}
}
</script>"""


class Handler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_GET(self):
        if self.path.startswith("/rooms/"):
            data = (
                (root / "frontend/dist/index.html")
                .read_text()
                .replace("<head>", "<head>" + js)
                .encode()
            )
            self.send_response(200)
            self.end_headers()
            self.wfile.write(data)
        else:
            super().do_GET()


server = http.server.ThreadingHTTPServer(
    ("127.0.0.1", 18281), functools.partial(Handler, directory=root / "frontend/dist")
)
threading.Thread(target=server.serve_forever, daemon=True).start()


async def main(channel):
    ui = UI(channel)
    for d, n in [(0, 0), (125, 0), (125, 180)]:
        target = (
            await ui.call(
                "Target.createTarget",
                {"url": f"http://127.0.0.1:18281/rooms/ABCD1234?delay={d}&num={n}"},
            )
        )["targetId"]
        s = (await ui.call("Target.attachToTarget", {"targetId": target, "flatten": True}))[
            "sessionId"
        ]
        await ui.call(
            "Emulation.setDeviceMetricsOverride",
            {"width": 1440, "height": 1000, "deviceScaleFactor": 1, "mobile": False},
            s,
        )
        await ui.wait(s, "!!document.querySelector('[data-testid=board-world]')")
        await ui.click(s, 'button[aria-label="Карандаш"]')
        await ui.evaluate(
            s,
            """window.times=[]; window.released=0; window.observe=()=>{
    const drawings=document.querySelector('.board-drawings');
    let last='';
    const check=()=>{const next=Array.from(drawings.querySelectorAll('polyline')).filter(el=>!el.getAttribute('data-object-id')?.startsWith('existing')).map(el=>el.getAttribute('data-testid')?'committed':'preview').join();
      if(next!==last){times.push([next,Math.round(performance.now())]);last=next}}
    new MutationObserver(check).observe(drawings,{childList:true,subtree:true,attributes:true});check()
  }; observe();document.addEventListener('pointerup',()=>released=performance.now(),{once:true});true""",
        )
        await ui.drag(s, {"x": 260, "y": 610}, {"x": 430, "y": 650})
        await ui.wait(s, "times.some(([t])=>t==='committed')")
        print(
            d,
            n,
            await ui.evaluate(s, "times.map(([t,ms])=>[t,Math.round(ms-released)])"),
            flush=True,
        )
        await ui.click(s, 'button[aria-label="Перемещение доски"]')
        await ui.evaluate(
            s,
            "window.frameTimes=[]; window.goFrame=true; function frame(ts){frameTimes.push(ts);if(goFrame)requestAnimationFrame(frame)} requestAnimationFrame(frame); true",
        )
        await ui.call(
            "Input.dispatchMouseEvent",
            {"type": "mousePressed", "button": "left", "x": 300, "y": 400, "buttons": 1},
            s,
        )
        await ui.call("Performance.enable", {}, s)

        async def stats(session):
            return {
                m["name"]: m["value"]
                for m in (await ui.call("Performance.getMetrics", {}, session))["metrics"]
            }

        before = await stats(s)
        start = asyncio.get_running_loop().time()
        for i in range(180):
            now = asyncio.get_running_loop().time()
            await asyncio.sleep(max(0, start + i / 120 - now))
            await ui.call(
                "Input.dispatchMouseEvent",
                {"type": "mouseMoved", "button": "left", "x": 300 + i, "y": 400, "buttons": 1},
                s,
            )
        after = await stats(s)
        await ui.call(
            "Input.dispatchMouseEvent",
            {"type": "mouseReleased", "button": "left", "x": 479, "y": 400},
            s,
        )
        print(
            {
                k: round(after[k] - before[k], 4)
                for k in (
                    "TaskDuration",
                    "ScriptDuration",
                    "LayoutCount",
                    "LayoutDuration",
                    "RecalcStyleCount",
                    "RecalcStyleDuration",
                )
            },
            await ui.evaluate(
                s,
                "goFrame=false; [frameTimes.length,Math.max(...frameTimes.slice(1).map((x,i)=>x-frameTimes[i])),document.querySelector('.board-world').style.transform]",
            ),
            flush=True,
        )
        await ui.call("Target.closeTarget", {"targetId": target})


async def run():
    with tempfile.TemporaryDirectory() as profile:
        p = subprocess.Popen(
            [
                os.environ.get(
                    "DETECTIVE_CHROME_BIN",
                    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
                ),
                "--headless=new",
                "--remote-debugging-port=18282",
                "--user-data-dir=" + profile,
                "--no-first-run",
                "--disable-background-networking",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            async with httpx.AsyncClient() as probe:
                for _ in range(100):
                    try:
                        h = await probe.get("http://127.0.0.1:18282/json/version")
                        uri = h.json()["webSocketDebuggerUrl"]
                        break
                    except Exception:
                        await asyncio.sleep(0.1)
                else:
                    raise RuntimeError("chrome unavailable")
            async with connect(uri, proxy=None, max_size=2**22) as ws:
                await main(ws)
        finally:
            p.terminate()
            p.wait(timeout=5)


if __name__ == "__main__":
    asyncio.run(run())
