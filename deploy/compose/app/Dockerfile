FROM python:3.12-slim-bookworm
RUN groupadd --system --gid 65532 borril \
 && useradd --system --uid 65532 --gid 65532 --no-create-home --shell /usr/sbin/nologin borril
COPY sdk/python/borril /opt/borril-sdk/borril
COPY deploy/compose/app/app.py /opt/app/app.py
ENV PYTHONPATH=/opt/borril-sdk PYTHONUNBUFFERED=1
USER 65532:65532
WORKDIR /opt/app
ENTRYPOINT ["python", "/opt/app/app.py"]
