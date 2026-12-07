"""Executable spec of the streaming algorithm: proves it equals the reference loop.

The reference re-masks and re-merges a rolling 6-day window for every output day. This script
runs the REFERENCE `process_files_array` (Numba replaced by plain Python, heavy imports stubbed,
so only numpy + pandas are needed) against `run_fast`, which:
  1. masks (DEM nanmask + invalid classes) and merges Terra/Aqua ONCE per input day, at ingest;
  2. per output day: copies the current merged frame, applies spatial correction to it,
     THEN applies `> 100 -> NaN` to the 6-day stack (order matters: the spatial gap ratio counts
     values > 100 as present), interpolates, clips, zeroes DEM < 1000 m.
Output arrays and pixel counters must match bit for bit on every option combo.
Expected: 54/54 combos equal; deliberately breaking the step order gives 54/54 mismatches.

  python bench/oracle_equivalence.py [path/to/reference/source]
Default reference source: a checkout of haytamelyo/SnowMapPy @ 5e13e83 in .reference-src/
(`git clone https://github.com/haytamelyo/SnowMapPy .reference-src && git -C .reference-src checkout 5e13e83`).
Use `run_fast` as the model for the compiled core's per-day pipeline.
"""
import sys, types, numpy as np, pandas as pd

import os
REF_SRC = os.path.abspath(sys.argv[1]) if len(sys.argv) > 1 else os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", ".reference-src")
# --- stubs so the reference module imports without numba/xarray/tqdm/dask ---
nb=types.ModuleType("numba"); nb.njit=lambda *a,**k:(a[0] if a and callable(a[0]) else (lambda f:f)); nb.prange=range; nb.jit=nb.njit
sys.modules["numba"]=nb
import importlib.abc, importlib.machinery
ROOTS={"xarray","geopandas","rasterio","rioxarray","pyproj","zarr","numcodecs","ee","geemap","xee","tqdm","questionary","affine","shapely","dask","psutil"}
class Any:
    def __getattr__(s,n): return Any()
    def __call__(s,*a,**k): return Any()
    def __iter__(s): return iter(())
    def __mro_entries__(s,b): return (object,)
class Stub(types.ModuleType):
    __path__=[]
    def __getattr__(s,n):
        if n.startswith("__"): raise AttributeError(n)
        return Any()
class F(importlib.abc.MetaPathFinder, importlib.abc.Loader):
    def find_spec(s,name,path,target=None):
        return importlib.machinery.ModuleSpec(name,s,is_package=True) if name.split(".")[0] in ROOTS else None
    def create_module(s,spec): return Stub(spec.name)
    def exec_module(s,m): pass
sys.meta_path.insert(0,F())
import tqdm; tqdm.tqdm=lambda x,**k:x
import pyproj; pyproj.datadir=types.SimpleNamespace(get_data_dir=lambda: "")
sys.path.insert(0,REF_SRC)
import importlib
P=importlib.import_module("SnowMapPy.cloud.processor")
from SnowMapPy.core.quality import get_invalid_modis_classes
from SnowMapPy.core.temporal import interpolate_temporal
from SnowMapPy._numba_kernels import apply_old_spatial_snow_correction, apply_spatial_snow_correction, clip_values_3d
INV=np.array(get_invalid_modis_classes(),float)

def make(seed,ny=14,nx=11,days=40):
    r=np.random.default_rng(seed)
    dem=r.uniform(200,3800,(ny,nx)); dem[:2]=np.nan; dem[:,-1]=np.nan
    def s():
        v=np.round(r.uniform(0,100,(ny,nx,days))); v[r.random(v.shape)<.3]=100
        v[r.random(v.shape)<.03]=200; v[r.random(v.shape)<.4]=np.nan
        c=np.full(v.shape,np.nan); m=r.random(v.shape)<.3; c[m]=r.choice([200,201,211,237,239,250,254,1,25],m.sum())
        return v,c
    (mv,mc),(yv,yc)=s(),s()
    dates=pd.date_range("2020-01-01",periods=days)
    keep=np.ones(days,bool); keep[[7,8,20]]=False  # missing days
    return dem,mv,mc,yv,yc,dates,keep

def run_ref(dem,mv,mc,yv,yc,dates,keep,method,spatial):
    store={}
    for name,arr in [("m",mv),("y",yv),("mc",mc),("yc",yc)]:
        store[name]={d.strftime('%Y-%m-%d'):arr[...,i] for i,d in enumerate(dates) if keep[i]}
    def fake_load(ds,date,shape,var):
        return ds[date.strftime('%Y-%m-%d')].astype(np.float64).copy() if date.strftime('%Y-%m-%d') in ds else np.full(shape,np.nan)
    P._load_or_create_nan_array=fake_load
    class DS(dict):
        def __getitem__(s,k): return types.SimpleNamespace(values=mv) if k=="NDSI_Snow_Cover" else dict.__getitem__(s,k)
        sizes={"lat":mv.shape[0],"lon":mv.shape[1]}
    m=DS(store["m"])
    out,od,cnt=P.process_files_array(pd.DatetimeIndex(dates),range(-3,3),3,m,store["y"],store["mc"],store["yc"],dem,np.isnan(dem),3,2,"NDSI_Snow_Cover",method,spatial,False,True)
    return out,cnt

def run_fast(dem,mv,mc,yv,yc,dates,keep,method,spatial):
    """mask+merge each day ONCE at ingest, then per output day: spatial corr on current, >100, interp current."""
    nan=np.isnan(dem); ny,nx,T=mv.shape
    def frame(v,c,i):
        if not keep[i]: return np.full((ny,nx),np.nan)
        v=v[...,i].astype(np.float64).copy(); c=c[...,i].astype(np.float64).copy()
        v[nan]=np.nan; c[nan]=np.nan; v[np.isin(c,INV)]=np.nan; return v
    merged=[]
    for i in range(T):
        a,b=frame(mv,mc,i),frame(yv,yc,i)
        merged.append(np.where(np.isnan(a)&~np.isnan(b),b,a))
    out=np.empty((ny,nx,T-5)); cnt={k:[] for k in ["original_nan_count","spatial_filled_count","temporal_filled_count"]}
    for t in range(3,T-2):
        w=np.stack(merged[t-3:t+3],-1)
        cur=w[...,3].copy(); orig=np.sum(np.isnan(cur)&~nan); sf=0
        if spatial in("old","elevation_mean"): cur,sf=apply_old_spatial_snow_correction(cur,dem,threshold_elevation=1000.0)
        elif spatial in("new","neighbor_based"): cur,sf=apply_spatial_snow_correction(cur,dem,window_size=5,min_elevation=1000.0)
        w[...,3]=cur; w=np.where(w>100,np.nan,w)
        nb=np.sum(np.isnan(w[...,3])&~nan); w=interpolate_temporal(w,nan,method=method); na=np.sum(np.isnan(w[...,3])&~nan)
        w=clip_values_3d(w,0.0,100.0); f=w[...,3]; f[dem<1000]=0; out[...,t-3]=f
        cnt["original_nan_count"].append(int(orig)); cnt["spatial_filled_count"].append(int(sf)); cnt["temporal_filled_count"].append(int(nb-na))
    return out,cnt

bad=0
for seed in range(6):
    data=make(seed)
    for method in ["nearest","linear","cubic"]:
        for spatial in ["old","new","none"]:
            (a,ca),(b,cb)=run_ref(*data,method,spatial),run_fast(*data,method,spatial)
            a16,b16=a.astype(np.float16),b.astype(np.float16)
            same=np.array_equal(a.view(np.uint64),b.view(np.uint64)) or np.array_equal(np.nan_to_num(a,nan=-9),np.nan_to_num(b,nan=-9))
            c_ok=all(ca[k]==cb[k] for k in cb)
            if not(same and c_ok): bad+=1; print("MISMATCH",seed,method,spatial,same,c_ok)
print("combos tested:",6*9,"mismatches:",bad)
sys.exit(1 if bad else 0)
