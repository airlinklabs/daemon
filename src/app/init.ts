import { exec } from 'child_process';
import { promisify } from 'util';
import fs from 'fs';
import path from 'path';
import logger from '../utils/logger';

const execAsync = promisify(exec);

export async function init() {
    const isDockerInstalled = async () => {
        const command = process.platform === 'win32' ? 'docker --version' : 'which docker';

        try {
            await execAsync(command);
        } catch (error) {
            logger.error("Docker is not installed. Please install Docker and try again.", error);
            throw error;
        }
    };

    const isDockerRunning = async () => {
        const command = process.platform === 'win32' ? 'docker ps' : 'docker ps -q';

        try {
            await execAsync(command);
        } catch (error) {
            logger.error("Docker is not running. Please start Docker and try again.", error);
            process.exit(1);
        }
    };

    const checkWindowsDockerModem = () => {
        if (process.platform === 'win32') {
            logger.warn(
                'Running on Windows: automatic runtime patching of node_modules/docker-modem is disabled. ' +
                'If Docker named-pipe connections fail, use a local or pinned docker-modem package version instead.'
            );
        }
    };

    const envExists = () => fs.promises.access(path.resolve(process.cwd(), '.env'), fs.constants.F_OK)
        .catch(() => {
            logger.warn(".env file not found. Please rename example.env to .env file and try again.");
            process.exit(1);
        });

    try {
        await envExists();
        await isDockerInstalled();
        await isDockerRunning();
        checkWindowsDockerModem();
    } catch (error) {
        logger.error("Initialization error:", error);
    }
}
