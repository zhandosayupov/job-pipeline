

def test_old_screenshots_are_deleted_from_disk(tmp_path, clock):
    import os

    from jobpipe.services.retention import prune_screenshots

    d = tmp_path / "artifacts" / "app_x"
    d.mkdir(parents=True)
    old, new = d / "fill-1.png", d / "fill-2.png"
    old.write_bytes(b"p")
    new.write_bytes(b"p")
    t = clock.now().timestamp()
    os.utime(old, (t - 20 * 86400, t - 20 * 86400))
    os.utime(new, (t - 86400, t - 86400))
    assert prune_screenshots(tmp_path, clock, 14) == 1
    assert not old.exists() and new.exists()
