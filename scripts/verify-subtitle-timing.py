"""Real ffsubsync checks on controlled offset, drift and embedded-reference fixtures.

Run with a Python environment containing ffsubsync:
python scripts/verify-subtitle-timing.py --ffmpeg PATH --output NEW_DIRECTORY
No public media, network, user configuration or existing output is modified.
"""
import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import sys

sys.path.insert(0,str(Path(__file__).resolve().parents[1]/"skills"/"torrentx"))
from subtitle_timing import cues, synchronize


def timestamp(value):
    milliseconds=round(value*1000)
    return f"{milliseconds//3600000:02d}:{milliseconds//60000%60:02d}:{milliseconds//1000%60:02d},{milliseconds%1000:03d}"


def main():
    parser=argparse.ArgumentParser()
    parser.add_argument("--ffmpeg",type=Path,required=True)
    parser.add_argument("--output",type=Path,required=True)
    args=parser.parse_args()
    root=args.output.resolve();root.mkdir(parents=True,exist_ok=False)
    audit={"engine":"ffsubsync","success":False,"cases":[]}
    try:
        for mode in ("offset","drift","embedded"):
            reference, incoming=[],[]
            for index in range(45):
                start=12+index*17+(index%7)*1.17;end=start+1.6+(index%4)*.55
                scale=25/23.976 if mode=="drift" else 1
                reference.append(f"{index+1}\n{timestamp(start)} --> {timestamp(end)}\nReference {index+1}\n")
                incoming.append(f"{index+1}\n{timestamp(start*scale+7)} --> {timestamp(end*scale+7)}\nترجمة تجريبية {index+1}\n")
            ref=root/(mode+".reference.srt");source=root/(mode+".original.srt")
            ref.write_text("\n".join(reference),encoding="utf-8")
            source.write_text("\n".join(incoming),encoding="utf-8")
            original_hash=hashlib.sha256(source.read_bytes()).hexdigest()
            if mode=="embedded":
                video=root/"embedded-reference.mkv"
                subprocess.run([str(args.ffmpeg),"-hide_banner","-loglevel","error","-f","lavfi","-i","color=c=black:s=160x90:r=1:d=800",
                                "-i",str(ref),"-map","0:v","-map","1:s","-c:v","libx264","-preset","ultrafast","-c:s","srt",str(video)],check=True,timeout=30,capture_output=True)
                result=synchronize(str(video),str(source),reference_stream="s:0",tool="ffsubsync",timeout_seconds=45)
            else:
                result=synchronize(None,str(source),reference_subtitle_path=str(ref),tool="ffsubsync",timeout_seconds=45)
            (root/(mode+".result.json")).write_text(json.dumps(result,ensure_ascii=False,indent=2),encoding="utf-8")
            assert result["success"],result
            expected,actual=cues(ref),cues(result["output_file"])
            maximum=max(abs(a[0]-b[0]) for a,b in zip(expected,actual))
            assert len(actual)==45 and maximum<=.15,(mode,maximum)
            assert hashlib.sha256(source.read_bytes()).hexdigest()==original_hash
            audit["cases"].append({"mode":mode,"cues":len(actual),"maximum_start_error_seconds":round(maximum,3),"original_preserved":True,"timing_status":result["timing_status"]})
        audit["success"]=True
    finally:
        (root/"audit.json").write_text(json.dumps(audit,indent=2),encoding="utf-8")
    print(json.dumps(audit))


if __name__=="__main__":
    main()
