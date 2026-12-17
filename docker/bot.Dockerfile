# The example bot for compose.yaml: the official Hyperliquid Python SDK, unmodified, running
# tools/e2e_python_sdk.py against the shadowbook service.
FROM python:3.12-slim
RUN pip install --no-cache-dir hyperliquid-python-sdk==0.24.0
WORKDIR /bot
COPY tools/e2e_python_sdk.py docker/wait_and_run.py ./
ENTRYPOINT ["python", "wait_and_run.py"]
CMD ["python", "e2e_python_sdk.py"]
