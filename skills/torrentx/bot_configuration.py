"""Shared optional-bot configuration; preserve legacy files and the other bot."""
from pathlib import Path

from execution_lock import locked
from runtime_config import config_dir, read_json, write_json


def load(legacy_path):
    path=config_dir()/'bot_config.json'
    source=path if path.is_file() else Path(legacy_path)
    data=read_json(source)
    if not isinstance(data,dict):
        raise ValueError('bot_config.json must be an object')
    defaults={'telegram':{'token':'','allowed_chat_ids':[]},
              'discord':{'token':'','allowed_user_ids':[]}}
    for name,default in defaults.items():
        section=data.get(name,{})
        if not isinstance(section,dict):
            raise ValueError('Invalid bot configuration section: '+name)
        data[name]={**default,**section}
    return data


def save_section(section,data,legacy_path):
    if section not in ('telegram','discord') or not isinstance(data,dict):
        raise ValueError('Invalid bot configuration section')
    with locked(config_dir()/'bot_config.lock'):
        current=load(legacy_path)
        current[section]=data
        write_json(config_dir()/'bot_config.json',current)


def message_chunks(text,limit=3900):
    """Chat limits count UTF-16 code units, while Python indexes code points."""
    if not isinstance(text,str) or type(limit) is not int or not 2<=limit<=4000:
        raise ValueError('Invalid message or chunk limit')
    chunks=[];start=0;units=0
    for index,char in enumerate(text):
        size=2 if ord(char)>0xffff else 1
        if units+size>limit:
            chunks.append(text[start:index]);start=index;units=0
        units+=size
    if start<len(text):chunks.append(text[start:])
    return chunks
