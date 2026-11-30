#!/usr/bin/env python3
"""Автотрассировка платы через kroute.

    route.py <плата.kicad_pcb> [секунд] [--accept-partial]

Плату делает build.py, этот скрипт её только разводит: kroute прокладывает
дорожки на копии платы и сохраняет новую медь в <плата>.routes.json рядом
с платой. В саму плату трассы вносит следующий запуск build.py (node.finish
накладывает их через `kroute apply`), поэтому генератор остаётся
единственным источником платы.

После перестановки деталей старые трассы к плате не подходят: запустить
route.py заново (node.finish об этом скажет - kroute apply --verify).

Правила: ширины и зазоры - классы цепей в .kicad_pro (lib/gen/netclass.py),
дифпары и прочее - kroute.toml рядом с платой, иначе общий lib/gen/kroute.toml.

kroute - один бинарник: KROUTE, иначе kroute из PATH, иначе соседний
репозиторий ../autorouter/target/release/kroute(.exe).
"""
import json
import os
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))


def kroute():
    exe = os.environ.get("KROUTE") or shutil.which("kroute")
    if not exe:
        repo = os.path.dirname(os.path.dirname(HERE))
        for name in ("kroute.exe", "kroute"):
            p = os.path.join(os.path.dirname(repo), "autorouter", "target", "release", name)
            if os.path.exists(p):
                exe = p
                break
    if not exe:
        sys.exit("kroute не найден (задайте KROUTE)")
    return exe


def routes_path(pcb):
    return os.path.splitext(pcb)[0] + ".routes.json"


def config(pcb):
    own = os.path.join(os.path.dirname(pcb), "kroute.toml")
    return own if os.path.exists(own) else os.path.join(HERE, "kroute.toml")


def apply(pcb):
    """Наложить сохранённые трассы на свежесобранную плату (вызывает node.finish)."""
    routes = routes_path(pcb)
    r = subprocess.run([kroute(), "apply", pcb, routes, "-o", pcb],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise RuntimeError("kroute apply: %s" % (r.stdout.strip() or r.stderr.strip()))
    d = json.loads(r.stdout)
    return d.get("segments", 0), d.get("vias", 0)


def main():
    args = [a for a in sys.argv[1:] if not a.startswith("--")]
    accept_partial = "--accept-partial" in sys.argv
    pcb = os.path.abspath(args[0])
    secs = args[1] if len(args) > 1 else "120"
    routes = routes_path(pcb)
    png = os.path.splitext(pcb)[0] + ".routes.png"
    # kroute пишет трассы во временную папку; на место они встают, только если
    # разводка полная и чистая - иначе остаются старые (см. accept ниже)
    with tempfile.TemporaryDirectory() as tmp:
        new_routes = os.path.join(tmp, "routes.json")
        new_png = os.path.join(tmp, "routes.png")
        # копия платы с проектом и правилами: kroute и его DRC видят те же классы
        base = os.path.splitext(pcb)[0]
        for ext in (".kicad_pcb", ".kicad_pro", ".kicad_dru"):
            if os.path.exists(base + ext):
                shutil.copy(base + ext, os.path.join(tmp, "board" + ext))
        cmd = [kroute(), "route", os.path.join(tmp, "board.kicad_pcb"), "--strip", "--drc",
               "-c", config(pcb), "-t", secs, "-o", os.path.join(tmp, "routed.kicad_pcb"),
               "--emit", new_routes, "--png", new_png]
        print(" ".join(cmd))
        r = subprocess.run(cmd, capture_output=True, text=True, stdin=subprocess.DEVNULL)
        try:
            d = json.loads(r.stdout)
        except ValueError:
            sys.exit("kroute: %s" % (r.stdout.strip() or r.stderr.strip())[-1500:])
        if d.get("status") == "error":
            sys.exit("kroute: %s" % d.get("error"))
        report(d)
        # Принимаем только полную разводку без нарушений. "partial" у kroute - это,
        # например, висячий огрызок дорожки (track_dangling): KiCad DRC считает его
        # лишь предупреждением, и без этой проверки он ушёл бы в плату молча.
        drc = d.get("drc", {})
        bad = []
        if d.get("status") != "complete":
            bad.append("статус %s" % d.get("status"))
        if d.get("nets_unrouted"):
            bad.append("не разведено цепей: %d" % d["nets_unrouted"])
        if drc.get("routing_violations"):
            bad.append("нарушений трассировки: %d" % drc["routing_violations"])
        if drc.get("unconnected"):
            bad.append("несоединённых: %d" % drc["unconnected"])
        if bad and not accept_partial:
            keep = os.path.splitext(pcb)[0] + ".routes.rejected.json"
            if os.path.exists(new_routes):
                shutil.copy(new_routes, keep)
            sys.exit("РАЗВОДКА НЕ ПРИНЯТА (%s).\n%s остался прежним; отвергнутые трассы - %s.\n"
                     "Перезапустить, переставить детали или принять как есть: --accept-partial"
                     % ("; ".join(bad), os.path.basename(routes), os.path.basename(keep)))
        shutil.copy(new_routes, routes)
        stale = os.path.splitext(pcb)[0] + ".routes.rejected.json"
        if os.path.exists(stale):
            os.remove(stale)
        if os.path.exists(new_png):
            shutil.copy(new_png, png)
    print("трассы ->", routes)
    print("картинка ->", png)
    if r.returncode != 0 and not (bad and accept_partial):
        sys.exit(r.returncode)


def report(d):
    st, drc = d["stats"], d.get("drc", {})
    print("%s: разведено %d цепей, не разведено %d, via %d, %.0f мм, %.1f с"
          % (d["status"], d["nets_routed"], d["nets_unrouted"], st["vias"], st["length_mm"], st["time_s"]))
    for u in d["unrouted"]:
        print("  НЕ РАЗВЕДЕНО %s: %s %s" % (u["net"], u["reason"], u.get("at")))
    for p in d.get("pairs", []):
        print("  пара %s/%s: %s, вместе %.1f мм, перекос %.2f мм"
              % (p["p"], p["n"], p["status"], p["coupled_mm"], p["skew_mm"]))
    for n in d["notes"]:
        print("  заметка:", n)
    print("  DRC: нарушений трассировки %s, несоединённых %s" % (drc.get("routing_violations"), drc.get("unconnected")))
    for v in drc.get("routing_details", []):
        print("  НАРУШЕНИЕ %s: %s" % (v.get("type"), "; ".join(i.get("text", "") for i in v.get("items", []))))


if __name__ == "__main__":
    main()
