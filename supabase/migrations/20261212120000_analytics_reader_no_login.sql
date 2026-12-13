-- analytics_reader keeps its grants but no longer accepts direct logins.
ALTER ROLE analytics_reader NOLOGIN;
