"""libcmem.py LIBC_A BINARY: does BINARY contain the exact machine code of the C library's memcpy, memmove and memset"""
import sys,struct
a=open(sys.argv[1],'rb').read(); b=open(sys.argv[2],'rb').read()
p=8; M={}; names=b''
while p<len(a):
    h=a[p:p+60]; n=h[:16].decode().strip(); s=int(h[48:58]); d=a[p+60:p+60+s]
    if n=='//': names=d
    elif n.startswith('/') and n[1:].isdigit(): i=int(n[1:]); n=names[i:names.index(b'\n',i)].decode()
    M[n.rstrip('/')]=d; p+=60+s+(s&1)
for k in [k for k in M if k.split('.')[0] in ('memcpy','memmove','memset') or k.endswith(('memcpy.lo','memmove.lo','memset.lo'))]:
    o=M[k]; sh=struct.unpack_from('<Q',o,40)[0]; es,n,si=struct.unpack_from('<HHH',o,58)
    S=[struct.unpack_from('<IIQQQQIIQQ',o,sh+i*es) for i in range(n)]; st=S[si]
    for s in S:
        nm=o[st[4]+s[0]:].split(b'\0')[0].decode()
        if nm.startswith('.text') and s[5]: t=o[s[4]:s[4]+s[5]]; print(k,nm,len(t),'bytes, rep movsq' if b'\xf3\x48\xa5' in t else 'bytes, rep stosq' if b'\xf3\x48\xab' in t else 'bytes','| in binary:',b.count(t), '| hex',t[:40].hex())
print('binary',len(b),'rep movsq',b.count(b'\xf3\x48\xa5'),'rep movsb',b.count(b'\xf3\xa4'),'rep stosq',b.count(b'\xf3\x48\xab'))
