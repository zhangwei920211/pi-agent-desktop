import json
import pathlib
import sys
import tempfile

import psutil
import pythoncom
import win32gui
import win32process
from win32com.client import DispatchEx


def invoke(hwnd, operation, **params):
    request = {
        "adapterId": "autocad-com" if operation.startswith("acad_") else "office-com",
        "operation": operation,
        "targetHwnd": hwnd,
        "paramsJson": json.dumps(params),
        "userAudited": True,
    }
    print(json.dumps(request), flush=True)
    return json.loads(sys.stdin.buffer.readline())


def check(name):
    executable = {"Excel": "excel.exe", "Word": "winword.exe", "AutoCAD": "acad.exe"}[
        name
    ]
    assert not any(
        (process.info["name"] or "").lower() == executable
        for process in psutil.process_iter(["name"])
    )
    app = DispatchEx(name + ".Application")
    app.Visible = False
    docs = app.Workbooks if name == "Excel" else app.Documents
    if name == "AutoCAD" and docs.Count:
        assert docs.Count == 1 and app.ActiveDocument.GetVariable("DWGTITLED") == 0
        assert app.ActiveDocument.GetVariable("DBMOD") == 0 and not app.Visible
        doc = app.ActiveDocument
    else:
        assert docs.Count == 0
        doc = docs.Add()
    try:
        hwnd = app.HWND if name == "AutoCAD" else app.ActiveWindow.Hwnd
        process = psutil.Process(win32process.GetWindowThreadProcessId(hwnd)[1])
        if name == "Excel":
            doc.ActiveSheet.Name = "测试表"
            doc.ActiveSheet.Range("A1:T20").Value = "测试工作簿内容123"
            result = invoke(hwnd, "office_read_sheet_summary", sheet="测试表")
            assert result.get("previewRows", [[]])[-1][-1:] == ["测试工作簿内容123"], (
                result.get("error")
            )
            assert len(result["previewRows"]) == len(result["previewRows"][19]) == 20
            wrong = invoke(win32gui.GetDesktopWindow(), "office_read_sheet_summary")
            assert "target window mismatch" in wrong.get("error", ""), wrong.keys()
        elif name == "Word":
            doc.Content.Text = "Honey 临时文档"
            with tempfile.TemporaryDirectory() as folder:
                pdf = pathlib.Path(folder) / "导出测试.pdf"
                result = invoke(
                    hwnd, "office_export_pdf", app="word", outputPath=str(pdf)
                )
                assert result.get("outputPath") == str(pdf), result
                assert pdf.read_bytes().startswith(b"%PDF-")
        else:
            assert not app.Visible and doc.ModelSpace.Count == 0
            assert invoke(hwnd, "acad_export_layer_table")["layerCount"] > 0
            line = {
                "points": [[0, 0], [10.5, 10], [25, 10]],
                "closed": True,
                "layer": "0",
            }
            assert (
                "invalid_payload"
                in invoke(hwnd, "acad_draw_polyline_batch", polylines=[line, {}])[
                    "error"
                ]
            )
            assert doc.ModelSpace.Count == 0
            wrong = invoke(
                win32gui.GetDesktopWindow(), "acad_draw_polyline_batch", **line
            )
            assert "com_target_mismatch" in wrong.get("error", ""), wrong.keys()
            assert doc.ModelSpace.Count == 0
            result = invoke(
                hwnd,
                "acad_draw_polyline_batch",
                polylines=[line, {"points": [[0, 0], [-1, 2]]}],
            )
            assert result.get("createdCount") == doc.ModelSpace.Count == 2, result
            entity = doc.HandleToObject(result["handles"][0])
            assert entity.ObjectName == "AcDbPolyline" and entity.Closed
            assert tuple(entity.Coordinates) == (0, 0, 10.5, 10, 25, 10)
        print(name, "verified", file=sys.stderr)
    finally:
        doc.Close(False)
        if not docs.Count or (
            name == "AutoCAD"
            and docs.Count == 1
            and app.ActiveDocument.Saved
            and app.ActiveDocument.GetVariable("DWGTITLED") == 0
            and not app.Visible
        ):
            try:
                app.Quit()
            except pythoncom.com_error:
                process.wait(timeout=10)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Assertions must be enabled")
    for program in ("Excel", "Word", "AutoCAD"):
        check(program)
